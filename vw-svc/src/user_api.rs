//! This module implements the user api trait `[vw_api::VwUserApi]`
use crate::{
    auth, db, keys, oxide,
    reconciler::{
        validate_environment_name, validate_object_names, validate_user_name,
    },
    relay,
};
use dropshot::{ApiDescription, BuildError, ConfigDropshot};
use slog::{error, info, o};
use slog_error_chain::InlineErrorChain;
use std::{net::SocketAddr, sync::Arc};
use tokio::sync::Notify;
use vw_api::VwUserApi;
use vw_api_types_versions::v1::UserEnvironmentPathParam;

use crate::{Context, ServerArgs};

pub struct UserApi {}
impl VwUserApi for UserApi {
    type Context = Arc<Context>;

    async fn get_environments(
        rqctx: dropshot::RequestContext<Self::Context>,
    ) -> Result<
        dropshot::HttpResponseOk<
            dropshot::ResultsPage<vw_api_types_versions::latest::Environment>,
        >,
        dropshot::HttpError,
    > {
        let caller = auth::authorize_caller(rqctx).await?;
        let environments = db::list_user_environments(&caller.name)?;
        // This endpoint takes no pagination parameters, so the caller's
        // environments are always returned as one complete page. If a limit
        // and page selector are ever added to the endpoint, this becomes a
        // `ResultsPage::new` call with a selector keyed on environment name.
        Ok(dropshot::HttpResponseOk(dropshot::ResultsPage {
            next_page: None,
            items: environments,
        }))
    }

    async fn create_environment(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::EnvironmentPathParam,
        >,
        body: dropshot::TypedBody<
            vw_api_types_versions::latest::EnvironmentCreate,
        >,
    ) -> Result<
        dropshot::HttpResponseCreated<
            vw_api_types_versions::latest::SshKeyPair,
        >,
        dropshot::HttpError,
    > {
        let reconcile = rqctx.context().reconcile.clone();
        let log = rqctx.log.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let name = path_params.into_inner().name;
        let requested = body.into_inner();

        // Both halves become part of an Oxide instance name, so both have to
        // survive being parsed back out of one.
        validate_environment_name(&name).map_err(|e| {
            info!(log, "rejecting environment name"; "name" => &name);
            dropshot::HttpError::for_bad_request(None, e)
        })?;
        validate_user_name(&caller.name).map_err(|e| {
            info!(log, "rejecting caller name"; "user" => &caller.name);
            dropshot::HttpError::for_bad_request(None, e)
        })?;
        // Both are legal on their own and still too long together, which the
        // rack would not say until the reconciler tried to create the instance.
        validate_object_names(&caller.name, &name).map_err(|e| {
            info!(log, "rejecting environment name as too long";
                "user" => &caller.name, "name" => &name,
            );
            dropshot::HttpError::for_bad_request(None, e)
        })?;

        // What was asked for, then what the image asked for carries, then the
        // release everything was on before there was a choice. Never what
        // happens to be newest.
        let toolchain = requested
            .toolchain
            .clone()
            .or_else(|| {
                requested.vivado_image.as_deref().and_then(
                    vw_api_types_versions::latest::Toolchain::of_image,
                )
            })
            .unwrap_or_default();

        // Pin the images now rather than at reconcile time, so publishing a
        // newer image never changes what an existing environment boots. This
        // is also where an explicitly named image gets validated.
        let images = if oxide::is_configured() {
            let session = oxide::session()?;
            Some(
                session
                    .resolve_images(
                        &toolchain,
                        requested.vivado_image.as_deref(),
                        requested.helios_image.as_deref(),
                        requested.artifact_image.as_deref(),
                    )
                    .await
                    .inspect_err(|e| {
                        info!(log, "cannot resolve environment images";
                            "environment" => &name,
                            "toolchain" => %toolchain,
                            "error" => %e,
                        );
                    })?,
            )
        } else {
            // No rack to resolve against, so the environment is a bare
            // record. Accepting an image the service can neither validate nor
            // ever use would look like it took effect, so say so instead.
            if requested.vivado_image.is_some()
                || requested.helios_image.is_some()
                || requested.artifact_image.is_some()
            {
                info!(log, "image requested with no oxide backend";
                    "environment" => &name,
                );
                return Err(dropshot::HttpError::for_bad_request(
                    None,
                    String::from(
                        "this service has no oxide backend configured, so it \
                         cannot resolve or honor an image",
                    ),
                ));
            }
            None
        };

        let key = UserEnvironmentPathParam {
            user: caller.name.clone(),
            name,
        };
        // Every environment gets its own keypair, generated here and kept
        // alongside it. Without one the instances come up with no way in.
        let ssh_key =
            keys::generate(&key.user, &key.name).inspect_err(|e| {
                error!(log, "cannot generate an ssh key";
                    "user" => &key.user,
                    "environment" => &key.name,
                    InlineErrorChain::new(e),
                );
            })?;

        db::create_environment(key, toolchain, images, &ssh_key)?;

        // Provision it now rather than on the next tick.
        reconcile.notify_one();

        // Handed back so the caller can save it straight away; the same pair
        // stays available from the keys endpoint.
        Ok(dropshot::HttpResponseCreated(ssh_key))
    }

    async fn sync_plan(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::TargetPathParam,
        >,
        body: dropshot::TypedBody<vw_api_types_versions::latest::TreeManifest>,
    ) -> Result<
        dropshot::HttpResponseOk<vw_api_types_versions::latest::SyncPlan>,
        dropshot::HttpError,
    > {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let target = path_params.into_inner();
        let manifest = body.into_inner();

        let agent = relay::Agent::resolve(
            &caller.name,
            &target.name,
            &target.workspace,
            target.kind,
            &args,
        )
        .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        // Every sync begins here, which makes this the place to hand the
        // instance the credentials its build will fetch dependencies with.
        // Sent each time rather than once: an instance rebuilt underneath us
        // comes back with none, and the failure that causes shows up much
        // later as a build that cannot reach a private repository.
        agent
            .give_credentials(&caller, &log)
            .await
            .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        // And tell it where the artifacts it builds should go, if it has not
        // been told since this service last restarted. Only vivado builds
        // images, and only the artifact instance knows the key — this service
        // is the one place that can see both.
        crate::wiring::ensure(
            &caller.name,
            &target.name,
            &target.workspace,
            target.kind,
            &args,
            &agent,
            &log,
        )
        .await;

        let plan = agent
            .client
            .sync_plan(&agent.environment, &agent.workspace, &manifest)
            .await
            .map_err(|e| agent.failed(e))
            .inspect_err(|e| log_relay_failure(&log, &target, e))?
            .into_inner();

        Ok(dropshot::HttpResponseOk(plan))
    }

    async fn sync_blob(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::TargetBlobPathParam,
        >,
        body: dropshot::UntypedBody,
    ) -> Result<dropshot::HttpResponseUpdatedNoContent, dropshot::HttpError>
    {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let params = path_params.into_inner();
        let target = vw_api_types_versions::latest::TargetPathParam {
            name: params.name.clone(),
            workspace: params.workspace.clone(),
            kind: params.kind,
        };

        let agent = relay::Agent::resolve(
            &caller.name,
            &params.name,
            &params.workspace,
            params.kind,
            &args,
        )
        .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        agent
            .client
            .sync_blob(
                &agent.environment,
                &agent.workspace,
                params.digest.0.as_str(),
                body.as_bytes().to_vec(),
            )
            .await
            .map_err(|e| agent.failed(e))
            .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        Ok(dropshot::HttpResponseUpdatedNoContent())
    }

    async fn sync_commit(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::TargetPathParam,
        >,
        body: dropshot::TypedBody<vw_api_types_versions::latest::TreeManifest>,
    ) -> Result<
        dropshot::HttpResponseOk<vw_api_types_versions::latest::CommitResult>,
        dropshot::HttpError,
    > {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let target = path_params.into_inner();
        let manifest = body.into_inner();

        let agent = relay::Agent::resolve(
            &caller.name,
            &target.name,
            &target.workspace,
            target.kind,
            &args,
        )
        .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        let result = agent
            .client
            .sync_commit(&agent.environment, &agent.workspace, &manifest)
            .await
            .map_err(|e| agent.failed(e))
            .inspect_err(|e| log_relay_failure(&log, &target, e))?
            .into_inner();

        info!(log, "relayed a source sync";
            "environment" => &target.name,
            "target" => %target.kind,
            "created" => result.created,
            "updated" => result.updated,
            "deleted" => result.deleted,
            "unchanged" => result.unchanged,
        );

        Ok(dropshot::HttpResponseOk(result))
    }

    async fn sync_clear(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::TargetPathParam,
        >,
    ) -> Result<
        dropshot::HttpResponseOk<vw_api_types_versions::latest::CommitResult>,
        dropshot::HttpError,
    > {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let target = path_params.into_inner();

        let agent = relay::Agent::resolve(
            &caller.name,
            &target.name,
            &target.workspace,
            target.kind,
            &args,
        )
        .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        let result = agent
            .client
            .sync_clear(&agent.environment, &agent.workspace)
            .await
            .map_err(|e| agent.failed(e))
            .inspect_err(|e| log_relay_failure(&log, &target, e))?
            .into_inner();

        info!(log, "cleared a source tree";
            "environment" => &target.name,
            "target" => %target.kind,
            "deleted" => result.deleted,
        );

        Ok(dropshot::HttpResponseOk(result))
    }

    async fn clean_build_output(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::TargetPathParam,
        >,
    ) -> Result<
        dropshot::HttpResponseOk<vw_api_types_versions::latest::CleanResult>,
        dropshot::HttpError,
    > {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let target = path_params.into_inner();

        let agent = relay::Agent::resolve(
            &caller.name,
            &target.name,
            &target.workspace,
            target.kind,
            &args,
        )
        .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        let cleaned = agent
            .client
            .clean_build_output(&agent.environment, &agent.workspace)
            .await
            .map_err(|e| agent.failed(e))
            .inspect_err(|e| log_relay_failure(&log, &target, e))?
            .into_inner();

        info!(log, "removed build output";
            "environment" => &target.name,
            "target" => %target.kind,
            "bytes" => cleaned.bytes,
        );

        Ok(dropshot::HttpResponseOk(cleaned))
    }

    async fn driver_cargo(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::WorkspacePathParam,
        >,
        query: dropshot::Query<vw_api_types_versions::latest::DriverQuery>,
        websock: dropshot::WebsocketConnection,
    ) -> dropshot::WebsocketChannelResult {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let params = path_params.into_inner();
        let name = params.name;
        let workspace = params.workspace;
        let query = query.into_inner();

        // Helios, not vivado: the driver's target is native there and its
        // pinned toolchain is installed there.
        let target = vw_api_types_versions::latest::TargetPathParam {
            name: name.clone(),
            workspace: workspace.clone(),
            kind: vw_api_types_versions::latest::TargetKind::Helios,
        };
        let agent = relay::Agent::resolve(
            &caller.name,
            &name,
            &workspace,
            vw_api_types_versions::latest::TargetKind::Helios,
            &args,
        )
        .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        // A build fetches the driver's dependencies from github like any
        // other, so the instance needs the caller's credentials first.
        agent
            .give_credentials(&caller, &log)
            .await
            .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        // And where its artifacts go, for the same reason a sync does it: the
        // build uploads the moment cargo is done, and an instance nobody has
        // told yet would build the driver and keep it to itself.
        crate::wiring::ensure(
            &caller.name,
            &name,
            &workspace,
            vw_api_types_versions::latest::TargetKind::Helios,
            &args,
            &agent,
            &log,
        )
        .await;

        // Where the vivado instance publishes its anodizer output, which the
        // driver may be built against. Named rather than handed over as a
        // credential: it is a bucket in the same store, opened by the same
        // key the instance was just given for its own. Missing only when the
        // store cannot be reached, in which case a driver that needs the
        // output is told so by the instance, and one that does not is built
        // regardless.
        let anodized_bucket = match crate::wiring::store_for(
            &caller.name,
            &name,
            &workspace,
            vw_api_types_versions::latest::TargetKind::Vivado,
            &args,
        )
        .await
        {
            Ok(store) => Some(store.bucket),
            Err(e) => {
                info!(log, "no store to read anodizer output from";
                    "environment" => &name,
                    "detail" => %e,
                );
                None
            }
        };

        info!(log, "running cargo over the driver";
            "environment" => &name,
            "user" => &caller.name,
            "command" => %query.command,
            "release" => query.release,
        );

        let query = vw_api_types_versions::latest::AgentDriverQuery {
            command: query.command,
            diagnostics: query.diagnostics,
            release: query.release,
            args: query.args,
            anodized_bucket,
        };
        let result = agent.join_driver_cargo(websock, &query).await;

        match &result {
            Ok(()) => info!(log, "driver cargo ended";
                "environment" => &name,
            ),
            Err(e) => log_relay_failure(&log, &target, e),
        }

        result.map_err(Into::into)
    }

    async fn anodize(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::WorkspacePathParam,
        >,
        query: dropshot::Query<vw_api_types_versions::latest::AnodizeQuery>,
        websock: dropshot::WebsocketConnection,
    ) -> dropshot::WebsocketChannelResult {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let params = path_params.into_inner();
        let name = params.name;
        let workspace = params.workspace;
        let query = query.into_inner();

        // Vivado, not helios: anodization is an nvc pass over the design, and
        // the design is on the machine the benches run on.
        let target = vw_api_types_versions::latest::TargetPathParam {
            name: name.clone(),
            workspace: workspace.clone(),
            kind: vw_api_types_versions::latest::TargetKind::Vivado,
        };
        let agent = relay::Agent::resolve(
            &caller.name,
            &name,
            &workspace,
            vw_api_types_versions::latest::TargetKind::Vivado,
            &args,
        )
        .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        // Building a bench against the result fetches its dependencies from
        // github like any other build, so the instance needs the caller's
        // credentials first.
        agent
            .give_credentials(&caller, &log)
            .await
            .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        // Told where its artifacts go before it runs, as a sync does: the
        // output is published as soon as it is current, and an instance that
        // had never been told would have nowhere to publish it.
        crate::wiring::ensure(
            &caller.name,
            &name,
            &workspace,
            vw_api_types_versions::latest::TargetKind::Vivado,
            &args,
            &agent,
            &log,
        )
        .await;

        info!(log, "anodizing";
            "environment" => &name,
            "user" => &caller.name,
            "bench" => query.bench.as_deref().unwrap_or("-"),
            "force" => query.force,
        );

        let result = agent.join_anodize(websock, &query).await;

        match &result {
            Ok(()) => info!(log, "anodization ended";
                "environment" => &name,
            ),
            Err(e) => log_relay_failure(&log, &target, e),
        }

        result.map_err(Into::into)
    }

    async fn bench_session(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::WorkspacePathParam,
        >,
        query: dropshot::Query<vw_api_types_versions::latest::BenchQuery>,
        websock: dropshot::WebsocketConnection,
    ) -> dropshot::WebsocketChannelResult {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let params = path_params.into_inner();
        let name = params.name;
        let workspace = params.workspace;
        let query = query.into_inner();

        let target = vw_api_types_versions::latest::TargetPathParam {
            name: name.clone(),
            workspace: workspace.clone(),
            kind: vw_api_types_versions::latest::TargetKind::Vivado,
        };

        let agent = relay::Agent::resolve(
            &caller.name,
            &name,
            &workspace,
            vw_api_types_versions::latest::TargetKind::Vivado,
            &args,
        )
        .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        // A bench build fetches the workspace's dependencies like any other,
        // so the instance needs the caller's credentials before it starts.
        agent
            .give_credentials(&caller, &log)
            .await
            .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        info!(log, "running testbenches";
            "environment" => &name,
            "user" => &caller.name,
            "filter" => query.filter.as_deref().unwrap_or("-"),
        );

        let result = agent.join_bench_session(websock, &query).await;

        match &result {
            Ok(()) => info!(log, "testbench run ended";
                "environment" => &name,
            ),
            Err(e) => log_relay_failure(&log, &target, e),
        }

        result.map_err(Into::into)
    }

    async fn vivado_session(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::WorkspacePathParam,
        >,
        query: dropshot::Query<
            vw_api_types_versions::latest::VivadoSessionQuery,
        >,
        websock: dropshot::WebsocketConnection,
    ) -> dropshot::WebsocketChannelResult {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let params = path_params.into_inner();
        let name = params.name;
        let workspace = params.workspace;
        let query = query.into_inner();

        let target = vw_api_types_versions::latest::TargetPathParam {
            name: name.clone(),
            workspace: workspace.clone(),
            kind: vw_api_types_versions::latest::TargetKind::Vivado,
        };

        let agent = relay::Agent::resolve(
            &caller.name,
            &name,
            &workspace,
            vw_api_types_versions::latest::TargetKind::Vivado,
            &args,
        )
        .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        // The worker will want to fetch this build's dependencies, and the
        // credentials for that are the caller's. Sent before the session
        // opens, because once it does this service is only moving frames.
        agent
            .give_credentials(&caller, &log)
            .await
            .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        info!(log, "joining a vivado session";
            "environment" => &name,
            "user" => &caller.name,
            "variant" => query.variant.as_deref().unwrap_or("-"),
        );

        let result = agent.join_vivado_session(websock, &query).await;

        match &result {
            Ok(()) => info!(log, "vivado session ended";
                "environment" => &name,
            ),
            Err(e) => log_relay_failure(&log, &target, e),
        }

        result.map_err(Into::into)
    }

    async fn generated_manifest(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::WorkspacePathParam,
        >,
    ) -> Result<
        dropshot::HttpResponseOk<vw_api_types_versions::latest::TreeManifest>,
        dropshot::HttpError,
    > {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let params = path_params.into_inner();
        let name = params.name;
        let workspace = params.workspace;

        let target = vw_api_types_versions::latest::TargetPathParam {
            name: name.clone(),
            workspace: workspace.clone(),
            kind: vw_api_types_versions::latest::TargetKind::Vivado,
        };
        let agent = relay::Agent::resolve(
            &caller.name,
            &name,
            &workspace,
            vw_api_types_versions::latest::TargetKind::Vivado,
            &args,
        )
        .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        let manifest = agent
            .client
            .generated_manifest(&agent.environment, &agent.workspace)
            .await
            .map_err(|e| agent.failed(e))
            .inspect_err(|e| log_relay_failure(&log, &target, e))?
            .into_inner();

        info!(log, "reported generated ip";
            "environment" => &name,
            "files" => manifest.entries.len(),
        );

        Ok(dropshot::HttpResponseOk(manifest))
    }

    async fn generated_file(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::WorkspacePathParam,
        >,
        query: dropshot::Query<
            vw_api_types_versions::latest::GeneratedFileQuery,
        >,
    ) -> Result<
        dropshot::HttpResponseOk<dropshot::FreeformBody>,
        dropshot::HttpError,
    > {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let params = path_params.into_inner();
        let name = params.name;
        let workspace = params.workspace;
        let wanted = query.into_inner().path;

        let target = vw_api_types_versions::latest::TargetPathParam {
            name: name.clone(),
            workspace: workspace.clone(),
            kind: vw_api_types_versions::latest::TargetKind::Vivado,
        };
        let agent = relay::Agent::resolve(
            &caller.name,
            &name,
            &workspace,
            vw_api_types_versions::latest::TargetKind::Vivado,
            &args,
        )
        .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        let contents = agent
            .client
            .generated_file(&agent.environment, &agent.workspace, &wanted)
            .await
            .map_err(|e| agent.failed(e))
            .inspect_err(|e| log_relay_failure(&log, &target, e))?
            .into_inner();

        // Small text files, read whole rather than streamed: a wrapper is a
        // few kilobytes and there is nothing to gain from frames.
        let bytes = futures::TryStreamExt::try_fold(
            contents.into_inner(),
            Vec::new(),
            |mut collected, chunk| async move {
                collected.extend_from_slice(&chunk);
                Ok(collected)
            },
        )
        .await
        .map_err(|e| {
            dropshot::HttpError::for_internal_error(format!(
                "reading a generated file from the instance: {e}"
            ))
        })?;

        Ok(dropshot::HttpResponseOk(
            dropshot::Body::with_content(bytes).into(),
        ))
    }

    async fn flush_artifacts(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::WorkspacePathParam,
        >,
    ) -> Result<
        dropshot::HttpResponseOk<vw_api_types_versions::latest::ArtifactFlush>,
        dropshot::HttpError,
    > {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let params = path_params.into_inner();
        let name = params.name;
        let workspace = params.workspace;

        // The vivado instance is the only one that fills the store; helios
        // does not produce artifacts and the artifact instance holds them
        // rather than making them.
        let target = vw_api_types_versions::latest::TargetPathParam {
            name: name.clone(),
            workspace: workspace.clone(),
            kind: vw_api_types_versions::latest::TargetKind::Vivado,
        };
        let agent = relay::Agent::resolve(
            &caller.name,
            &name,
            &workspace,
            vw_api_types_versions::latest::TargetKind::Vivado,
            &args,
        )
        .inspect_err(|e| log_relay_failure(&log, &target, e))?;

        let flushed = agent
            .client
            .flush_artifacts(&agent.environment, &agent.workspace)
            .await
            .map_err(|e| agent.failed(e))
            .inspect_err(|e| log_relay_failure(&log, &target, e))?
            .into_inner();

        info!(log, "flushed an environment's artifacts";
            "environment" => &name,
            "uploaded" => flushed.uploaded,
            "settled" => flushed.settled,
        );

        // The client's generated type and the API's own are different types
        // with the same shape, so it is copied across rather than passed on.
        Ok(dropshot::HttpResponseOk(
            vw_api_types_versions::latest::ArtifactFlush {
                uploaded: flushed.uploaded as usize,
                settled: flushed.settled,
            },
        ))
    }

    async fn get_artifacts(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::WorkspacePathParam,
        >,
    ) -> Result<
        dropshot::HttpResponseOk<Vec<vw_api_types_versions::latest::Artifact>>,
        dropshot::HttpError,
    > {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let params = path_params.into_inner();
        let name = params.name;
        let workspace = params.workspace;

        let mut found = Vec::new();
        // Every kind that has a bucket, so one listing answers "what did this
        // environment build" rather than "what did one half of it build".
        for kind in [
            vw_api_types_versions::latest::TargetKind::Vivado,
            vw_api_types_versions::latest::TargetKind::Helios,
        ] {
            let credentials = match crate::wiring::store_for(
                &caller.name,
                &name,
                &workspace,
                kind,
                &args,
            )
            .await
            {
                Ok(credentials) => credentials,
                Err(e) => {
                    error!(log, "cannot reach the object store";
                        "environment" => &name,
                        "kind" => %kind,
                        InlineErrorChain::new(&e),
                    );
                    return Err(e.into());
                }
            };

            match crate::artifacts::list(&credentials, kind).await {
                Ok(mut artifacts) => found.append(&mut artifacts),
                Err(e) => {
                    error!(log, "cannot list artifacts";
                        "environment" => &name,
                        "kind" => %kind,
                        InlineErrorChain::new(&e),
                    );
                    return Err(e.into());
                }
            }
        }

        found.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(dropshot::HttpResponseOk(found))
    }

    async fn clear_artifacts(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::WorkspacePathParam,
        >,
    ) -> Result<
        dropshot::HttpResponseOk<
            vw_api_types_versions::latest::ArtifactsCleared,
        >,
        dropshot::HttpError,
    > {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let params = path_params.into_inner();
        let name = params.name;
        let workspace = params.workspace;

        let mut cleared =
            vw_api_types_versions::latest::ArtifactsCleared::default();

        for kind in [
            vw_api_types_versions::latest::TargetKind::Vivado,
            vw_api_types_versions::latest::TargetKind::Helios,
        ] {
            let credentials = crate::wiring::store_for(
                &caller.name,
                &name,
                &workspace,
                kind,
                &args,
            )
            .await
            .inspect_err(|e| {
                error!(log, "cannot reach the object store";
                    "environment" => &name,
                    "kind" => %kind,
                    InlineErrorChain::new(e),
                );
            })?;

            let (removed, bytes) = crate::artifacts::clear(&credentials)
                .await
                .inspect_err(|e| {
                    error!(log, "cannot clear artifacts";
                        "environment" => &name,
                        "kind" => %kind,
                        InlineErrorChain::new(e),
                    );
                })?;

            cleared.removed += removed;
            cleared.bytes += bytes;
        }

        // Said plainly and after the fact: this is not recoverable, and the
        // record of who emptied what is the only thing left of it.
        info!(log, "cleared an environment's artifacts";
            "environment" => &name,
            "user" => &caller.name,
            "removed" => cleared.removed,
            "bytes" => cleared.bytes,
        );

        Ok(dropshot::HttpResponseOk(cleared))
    }

    async fn get_artifact(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::ArtifactPathParam,
        >,
    ) -> Result<
        dropshot::HttpResponseOk<dropshot::FreeformBody>,
        dropshot::HttpError,
    > {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let wanted = path_params.into_inner();

        let credentials = crate::wiring::store_for(
            &caller.name,
            &wanted.name,
            &wanted.workspace,
            wanted.kind,
            &args,
        )
        .await
        .inspect_err(|e| {
            error!(log, "cannot reach the object store";
                "environment" => &wanted.name,
                InlineErrorChain::new(e),
            );
        })?;

        let stream = crate::artifacts::fetch(&credentials, &wanted.artifact)
            .await
            .inspect_err(|e| {
                error!(log, "cannot fetch an artifact";
                    "environment" => &wanted.name,
                    "artifact" => &wanted.artifact,
                    InlineErrorChain::new(e),
                );
            })?;

        info!(log, "streaming an artifact";
            "environment" => &wanted.name,
            "kind" => %wanted.kind,
            "artifact" => &wanted.artifact,
        );

        // Passed through frame by frame as the store produces them, so an
        // image of any size costs this service no more memory than a small one.
        let body = dropshot::Body::wrap(http_body_util::StreamBody::new(
            futures::TryStreamExt::map_ok(stream, http_body::Frame::data),
        ));

        Ok(dropshot::HttpResponseOk(body.into()))
    }

    async fn get_environment_keys(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::EnvironmentPathParam,
        >,
    ) -> Result<
        dropshot::HttpResponseOk<vw_api_types_versions::latest::SshKeyPair>,
        dropshot::HttpError,
    > {
        // Scoped to the caller like every other endpoint here, so the private
        // key only ever goes back to the environment's owner.
        let caller = auth::authorize_caller(rqctx).await?;
        let key = UserEnvironmentPathParam {
            user: caller.name.clone(),
            name: path_params.into_inner().name,
        };
        Ok(dropshot::HttpResponseOk(db::get_environment_keys(key)?))
    }

    async fn get_workspaces(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::EnvironmentPathParam,
        >,
        query: dropshot::Query<
            vw_api_types_versions::latest::WorkspaceListQuery,
        >,
    ) -> Result<
        dropshot::HttpResponseOk<Vec<vw_api_types_versions::latest::Workspace>>,
        dropshot::HttpError,
    > {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let name = path_params.into_inner().name;
        let measure = query.into_inner().measure;

        // The vivado instance, because every sync reaches it and because it is
        // the one holding the build output whose size somebody asking this is
        // usually trying to account for.
        let instance = relay::Agent::resolve_instance(
            &caller.name,
            &name,
            vw_api_types_versions::latest::TargetKind::Vivado,
            &args,
        )
        .inspect_err(|e| {
            info!(log, "cannot reach the instance holding the workspaces";
                "environment" => &name,
                "user" => &caller.name,
                InlineErrorChain::new(e),
            );
        })?;

        let held = instance.workspaces(measure).await.inspect_err(|e| {
            error!(log, "cannot list the workspaces on an instance";
                "environment" => &name,
                "user" => &caller.name,
                InlineErrorChain::new(e),
            );
        })?;

        Ok(dropshot::HttpResponseOk(held))
    }

    async fn forget_workspace(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::WorkspacePathParam,
        >,
    ) -> Result<
        dropshot::HttpResponseOk<
            vw_api_types_versions::latest::WorkspaceForgotten,
        >,
        dropshot::HttpError,
    > {
        let log = rqctx.log.clone();
        let args = rqctx.context().server_args.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let params = path_params.into_inner();
        let (name, workspace) = (params.name, params.workspace);

        let mut forgotten =
            vw_api_types_versions::latest::WorkspaceForgotten::default();

        // The trees first. An instance that cannot be reached is reported
        // rather than skipped: half a workspace removed, silently, is the one
        // outcome nobody could act on.
        for kind in [
            vw_api_types_versions::latest::TargetKind::Vivado,
            vw_api_types_versions::latest::TargetKind::Helios,
        ] {
            let instance = relay::Agent::resolve(
                &caller.name,
                &name,
                &workspace,
                kind,
                &args,
            )
            .inspect_err(|e| {
                error!(log, "cannot reach an instance to forget a workspace";
                    "environment" => &name,
                    "workspace" => &workspace,
                    "kind" => %kind,
                    InlineErrorChain::new(e),
                );
            })?;

            let cleaned =
                instance.forget_workspace().await.inspect_err(|e| {
                    error!(log, "cannot forget a workspace on an instance";
                        "environment" => &name,
                        "workspace" => &workspace,
                        "kind" => %kind,
                        InlineErrorChain::new(e),
                    );
                })?;

            if cleaned.existed {
                forgotten.trees.push(kind);
            }
        }

        // Then the artifacts. The bucket itself is left standing: an empty one
        // costs the store nothing, and leaving it means a workspace of the
        // same name coming back finds its own bucket rather than a new one.
        for kind in [
            vw_api_types_versions::latest::TargetKind::Vivado,
            vw_api_types_versions::latest::TargetKind::Helios,
        ] {
            let credentials = crate::wiring::store_for(
                &caller.name,
                &name,
                &workspace,
                kind,
                &args,
            )
            .await
            .inspect_err(|e| {
                error!(log, "cannot reach the object store";
                    "environment" => &name,
                    "workspace" => &workspace,
                    "kind" => %kind,
                    InlineErrorChain::new(e),
                );
            })?;

            let (removed, bytes) = crate::artifacts::clear(&credentials)
                .await
                .inspect_err(|e| {
                    error!(log, "cannot clear a workspace's artifacts";
                        "environment" => &name,
                        "workspace" => &workspace,
                        "kind" => %kind,
                        InlineErrorChain::new(e),
                    );
                })?;

            forgotten.artifacts += removed;
            forgotten.bytes += bytes;
        }

        info!(log, "workspace forgotten";
            "environment" => &name,
            "workspace" => &workspace,
            "user" => &caller.name,
            "trees" => forgotten.trees.len(),
            "artifacts" => forgotten.artifacts,
        );

        Ok(dropshot::HttpResponseOk(forgotten))
    }

    async fn get_environment(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::EnvironmentPathParam,
        >,
    ) -> Result<
        dropshot::HttpResponseOk<vw_api_types_versions::latest::Environment>,
        dropshot::HttpError,
    > {
        let caller = auth::authorize_caller(rqctx).await?;
        let key = UserEnvironmentPathParam {
            user: caller.name.clone(),
            name: path_params.into_inner().name,
        };
        let env = db::get_environment_status(key)?;
        Ok(dropshot::HttpResponseOk(env))
    }

    async fn delete_environment(
        rqctx: dropshot::RequestContext<Self::Context>,
        path_params: dropshot::Path<
            vw_api_types_versions::latest::EnvironmentPathParam,
        >,
    ) -> Result<dropshot::HttpResponseDeleted, dropshot::HttpError> {
        let reconcile = rqctx.context().reconcile.clone();
        let caller = auth::authorize_caller(rqctx).await?;
        let key = UserEnvironmentPathParam {
            user: caller.name.clone(),
            name: path_params.into_inner().name,
        };
        db::delete_environment(key)?;

        // Tear the instances down now rather than on the next tick.
        reconcile.notify_one();

        Ok(dropshot::HttpResponseDeleted())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StartServerError {
    #[error("Server build error {0}")]
    ServerBuildError(#[from] BuildError),
    #[error("Unexpected server exit {0}")]
    ServerExit(String),
}

pub async fn start_server(
    server_args: ServerArgs,
    log: slog::Logger,
    bind_address: SocketAddr,
    tls: Option<crate::tls::Tls>,
    reconcile: Arc<Notify>,
) -> Result<(), StartServerError> {
    let scheme = crate::tls::scheme(&server_args);
    let context = Arc::new(Context {
        server_args,
        reconcile,
    });
    let cfg = ConfigDropshot {
        bind_address,
        default_request_body_max_bytes: usize::MAX,
        ..Default::default()
    };
    let lg = log.new(o!("component" => "user_api"));
    let api = api_description();

    // This API has endpoints that exist only from a given version onwards, so
    // each request has to say which version it is written against — dropshot
    // will not start a server that mixes versioned endpoints with no way to
    // pick between them. No default for a missing header: every client is
    // built from this repository and sends one, and answering a request that
    // did not say what it expects is how a client silently gets a version it
    // was not written for.
    let versions = dropshot::VersionPolicy::Dynamic(Box::new(
        dropshot::ClientSpecifiesVersionInHeader::new(
            http::header::HeaderName::from_static(vw_api::API_VERSION_HEADER),
            vw_api::latest_version(),
        ),
    ));

    // Shared rather than owned so that the certificate can be replaced under a
    // server that is already running. Dropping the last handle shuts the
    // server down, so this one outlives the follower task below.
    let server = Arc::new(
        dropshot::ServerBuilder::new(api, context, lg.clone())
            .config(cfg)
            .version_policy(versions)
            .tls(crate::tls::initial(tls.as_ref()))
            .start()?,
    );

    info!(lg, "listening on {scheme}://{}", server.local_addr());

    crate::tls::follow_renewals(server.clone(), tls, lg.clone());

    server
        .wait_for_shutdown()
        .await
        .map_err(StartServerError::ServerExit)
}

pub fn api_description() -> ApiDescription<Arc<Context>> {
    vw_api::vw_user_api_mod::api_description::<UserApi>().unwrap()
}

/// Say why a sync could not be passed on.
///
/// Every one of these is worth a line: an instance that is not up yet, an
/// address that has not appeared, an agent that refused. None of it is visible
/// from the response alone, which only says the sync did not happen.
fn log_relay_failure(
    log: &slog::Logger,
    target: &vw_api_types_versions::latest::TargetPathParam,
    error: &relay::RelayError,
) {
    slog::warn!(log, "cannot relay a source sync";
        "environment" => &target.name,
        "workspace" => &target.workspace,
        "target" => %target.kind,
        InlineErrorChain::new(error),
    );
}
