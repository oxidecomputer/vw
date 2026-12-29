//! this module contains functionality for interacting with an Oxide Cloud
//! Computer.

use std::sync::OnceLock;

use futures::StreamExt;
use oxide::{
    types, ClientCurrentUserExt, ClientDisksExt, ClientImagesExt,
    ClientInstancesExt, ClientSystemStatusExt, Error,
};
use slog::{info, warn, Logger};
use vw_api_types_versions::latest::{
    EnvironmentImages, ImageRef, KeptImage, OxideInstance, RecycledImage,
    Toolchain,
};

use crate::reconciler::{InstanceMap, UserInstance};

pub(crate) type OxideError = Error<types::Error>;

/// How many items to ask for per page when listing.
///
/// The Oxide API paginates and the client's `stream()` follows the page tokens
/// for us. Asking for everything in a single request instead — `limit` of
/// `u32::MAX` — leaves the control plane trying to satisfy a four-billion-item
/// query, which is a good way to have the request die at the transport layer
/// with nothing but "error sending request" to show for it.
const PAGE_SIZE: u32 = 100;

/// How long to give a single Oxide API call, in seconds.
///
/// The client's own default is 15 seconds, which creating an instance
/// comfortably exceeds — the control plane is still laying an image down on a
/// fresh disk. The request goes through regardless; it is only the client that
/// gives up, so a short timeout does not prevent the work, it just means the
/// reconciler never learns it succeeded and reports a failure for something
/// that worked.
const REQUEST_TIMEOUT_SECS: u64 = 300;

/// How long to give the initial connection, in seconds.
///
/// Set separately because it otherwise inherits [`REQUEST_TIMEOUT_SECS`], and
/// a rack that is simply not there should be reported in seconds rather than
/// minutes.
const CONNECT_TIMEOUT_SECS: u64 = 10;

/// Boot disk of every instance the reconciler creates.
///
/// One size for every kind, because it is the images rather than the work that
/// set the floor: the vivado image alone is 512 GiB and an instance's disk
/// cannot be smaller than the image laid down on it. Cpu and memory do vary —
/// see [`crate::reconciler::InstanceKind::shape`].
const BOOT_DISK_GIB: u64 = 600;

/// What marks an Oxide object as some vw service's.
///
/// Never used on its own. Every object is named `vwsvc-{deployment}-...`, with
/// the deployment always present, so that no deployment's prefix can be a
/// prefix of another's — see [`validate_deployment_name`].
const OBJECT_MARKER: &str = "vwsvc";

/// What marks a silo ssh key as some vw service's.
///
/// Deliberately not [`OBJECT_MARKER`], and the reason is the one asymmetry in
/// this whole scheme. Instances and disks live in a project, and a project is a
/// boundary: a vw service cannot see, let alone reap, another project's. The
/// silo ssh key list is scoped by nothing — it belongs to the token's user —
/// so it is the single place where one service can reach another's work, and
/// the only defence available is the name.
///
/// A name is not enough on its own, because it has to be recognized by the
/// *other* service's rule, which may be older than any rule written here. A
/// vw-svc predating deployment names claims every key beginning `vwsvc-` that
/// its own database does not want — which is every name a named deployment
/// produces. It re-reads that list every pass, so a key is gone within seconds
/// of being registered and an instance booting in that window comes up with no
/// way in. Nothing in this binary can change the old one's rule.
///
/// So keys are named outside the namespace that rule watches. `vwkey-` is not
/// `vwsvc-`, and a service looking for the latter cannot see these at all.
const KEY_MARKER: &str = "vwkey";

/// The deployment the name-handling functions assume when nothing has
/// initialized the global.
///
/// Only ever reached from tests: `serve` calls [`init_deployment`] before
/// anything can name or parse an object.
const TEST_DEPLOYMENT: &str = "test";

/// The prefix a deployment names and recognizes its objects by.
///
/// Instances are `vwsvc-{deployment}-{user}-{env}-{kind}` and their boot disks
/// take the instance's name. This prefix is the only thing that marks either as
/// this deployment's. Silo ssh keys are named apart, by
/// [`deployment_key_prefix`], for a reason that is worth reading before
/// changing anything here.
///
/// Anything without it belongs to somebody else — another deployment, or no vw
/// service at all — and is never touched, which is what keeps a reconciler pass
/// from deleting things that are not its business.
///
/// The deployment name is also what lets two vw services share an Oxide silo
/// user, and so a single `OXIDE_TOKEN`, without reaping each other's work. A
/// project separates the instances and disks, but it cannot separate the ssh
/// keys: the silo key list belongs to the token's user and is not scoped by
/// project, so nothing but this name reaches it.
fn deployment_prefix(deployment: &str) -> String {
    format!("{OBJECT_MARKER}-{deployment}")
}

/// The prefix a deployment names and recognizes its silo ssh keys by.
///
/// Keys are `vwkey-{deployment}-{user}-{env}`. Same shape as everything else
/// and the same disjointness argument — a deployment name cannot contain a
/// hyphen, so no deployment's key names begin with another's prefix — but
/// under a marker of their own. See [`KEY_MARKER`].
fn deployment_key_prefix(deployment: &str) -> String {
    format!("{KEY_MARKER}-{deployment}")
}

/// Which deployment this process is, as the prefix it names objects with.
///
/// Unset until [`init_deployment`] runs.
static PREFIX: OnceLock<String> = OnceLock::new();

/// The same, for the silo ssh keys it registers.
static KEY_PREFIX: OnceLock<String> = OnceLock::new();

/// Record which deployment this process is.
///
/// Called before anything can name or parse an Oxide object, which in practice
/// means first thing in `serve`. A second call is refused rather than allowed
/// to change the answer underneath objects already named by the first.
pub(crate) fn init_deployment(deployment: &str) -> Result<(), InitError> {
    validate_deployment_name(deployment)
        .map_err(InitError::InvalidDeployment)?;
    PREFIX
        .set(deployment_prefix(deployment))
        .map_err(|_| InitError::DeploymentAlreadyInitialized)?;
    KEY_PREFIX
        .set(deployment_key_prefix(deployment))
        .map_err(|_| InitError::DeploymentAlreadyInitialized)
}

/// Reject a deployment name that would not keep two deployments apart.
///
/// Ownership everywhere comes down to "the name starts with `{prefix}-`", and
/// a prefix is `vwsvc-{deployment}`. That rule only separates two deployments
/// when neither name is the other followed by a hyphen. Otherwise
/// `vwsvc-prod-west-ferris-alpha-vivado` starts with `vwsvc-prod-`, and `prod`
/// parses it as user `west-ferris` in environment `alpha` — a well formed
/// instance that is not in its database, so `prod` deletes it, reaps its boot
/// disk and reaps its ssh key.
///
/// Forbidding the hyphen outright makes every deployment's name space disjoint
/// from every other's without any deployment having to know what the others are
/// called. It is the same rule environment names follow, in
/// [`crate::reconciler::validate_environment_name`], for the same reason.
pub(crate) fn validate_deployment_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(String::from("deployment name cannot be empty"));
    }
    if name.contains('-') {
        return Err(format!(
            "'{name}' cannot contain '-'; it separates the parts of the \
             object names below it, and a deployment whose name were another's \
             plus a suffix would claim that deployment's instances"
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    {
        return Err(format!(
            "'{name}' may only contain lowercase letters and digits"
        ));
    }
    if !name.starts_with(|c: char| c.is_ascii_lowercase()) {
        return Err(format!("'{name}' must start with a lowercase letter"));
    }
    Ok(())
}

/// The prefix this deployment names and recognizes objects by.
///
/// A test deployment's when [`init_deployment`] has not run, so that the pure
/// name-handling functions below can be unit tested without a global to set up.
/// `serve` initializes before anything reads this, so the fallback is not
/// reachable in a running service — and it matters that it is not, since a
/// service that fell back would be naming and reaping objects as a deployment
/// that is not the one it was asked to be.
pub(crate) fn instance_prefix() -> &'static str {
    PREFIX
        .get_or_init(|| deployment_prefix(TEST_DEPLOYMENT))
        .as_str()
}

/// The prefix this deployment names and recognizes its silo ssh keys by.
pub(crate) fn ssh_key_prefix() -> &'static str {
    KEY_PREFIX
        .get_or_init(|| deployment_key_prefix(TEST_DEPLOYMENT))
        .as_str()
}

/// How to reach the Oxide API, recorded at startup.
///
/// Deliberately just the credentials rather than a live client — see
/// [`session`].
struct OxideConfig {
    endpoint: String,
    token: String,
    project: String,
}

/// `None` until [`init`] runs, and permanently `None` when the service was
/// started without Oxide credentials.
static OXIDE: OnceLock<Option<OxideConfig>> = OnceLock::new();

#[derive(Debug, thiserror::Error)]
pub(crate) enum InitError {
    #[error("the oxide configuration has already been initialized")]
    AlreadyInitialized,
    #[error("the deployment has already been initialized")]
    DeploymentAlreadyInitialized,
    #[error("invalid deployment name: {0}")]
    InvalidDeployment(String),
}

/// Error conditions for opening a session against the Oxide API.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionError {
    #[error("this service has no oxide backend configured")]
    NotConfigured,
    #[error("building the oxide client failed")]
    Client(#[source] oxide::OxideAuthError),
}

/// Error conditions for choosing an image to boot an instance from.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ImageError {
    #[error("no image named '{0}' is visible to this service")]
    NoSuchImage(String),
    #[error(
        "no {0} image is visible to this service; \
         name one explicitly to use a different image"
    )]
    NoMatchingImage(ImageFamily),
    #[error(
        "this service has no image for {wanted}; it has {}",
        if .available.is_empty() {
            String::from("no toolchain images at all")
        } else {
            .available
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        }
    )]
    NoToolchainImage {
        wanted: Toolchain,
        available: Vec<Toolchain>,
    },
    #[error("image '{image}' carries {carries}, not the {wanted} asked for")]
    WrongToolchain {
        image: String,
        carries: Toolchain,
        wanted: Toolchain,
    },
    // No `{0}`: log sites report this through `InlineErrorChain`, which
    // appends the source itself. See `PassError`.
    //
    // Boxed because the oxide client's error is large enough that carrying it
    // inline makes every `Result` in this module the size of a failure that
    // almost never happens. `RelayError` boxes its own for the same reason.
    #[error("listing images failed")]
    List(#[source] Box<OxideError>),
}

impl From<OxideError> for ImageError {
    fn from(value: OxideError) -> Self {
        ImageError::List(Box::new(value))
    }
}

/// Establish the connection to the Oxide API.
///
/// `endpoint` and `token` are both `None` when the service is being run
/// without an Oxide backend, in which case every call in this module reports
/// that it is not configured and the reconciler does not run.
pub(crate) fn init(
    endpoint: Option<&str>,
    token: Option<&str>,
    project: &str,
) -> Result<(), InitError> {
    let config = match (endpoint, token) {
        (Some(endpoint), Some(token)) => Some(OxideConfig {
            endpoint: endpoint.to_owned(),
            token: token.to_owned(),
            project: project.to_owned(),
        }),
        _ => None,
    };

    OXIDE.set(config).map_err(|_| InitError::AlreadyInitialized)
}

/// Open a session for one unit of work — a reconciler pass, or one API
/// request.
///
/// Built fresh each time rather than kept alive for the life of the process.
/// The reconciler polls on an interval, so a long-lived client's connections
/// would spend nearly all their time idle and be dropped by the far end before
/// the next use. Picking one of those back up surfaces as:
///
/// ```text
/// client error (SendRequest): connection error: peer closed connection
/// without sending TLS close_notify
/// ```
///
/// because rustls treats a close without `close_notify` as an error rather
/// than a clean EOF (curl and OpenSSL do not). At this call rate there is
/// nothing to gain from holding a connection open between passes, and a client
/// that outlives its work is just somewhere for that class of bug to live.
pub(crate) fn session() -> Result<Session, SessionError> {
    let config = config().ok_or(SessionError::NotConfigured)?;

    let client = oxide::Client::new_authenticated_config(
        &oxide::ClientConfig::default()
            .with_host_and_token(&config.endpoint, &config.token)
            .with_timeout(REQUEST_TIMEOUT_SECS)
            .with_connect_timeout(CONNECT_TIMEOUT_SECS),
    )
    .map_err(SessionError::Client)?;

    Ok(Session {
        client,
        project: config.project.clone(),
    })
}

/// A connection to the Oxide API, scoped to the project we manage.
pub(crate) struct Session {
    client: oxide::Client,
    project: String,
}

/// Whether this service has an Oxide backend to reconcile against.
pub(crate) fn is_configured() -> bool {
    config().is_some()
}

fn config() -> Option<&'static OxideConfig> {
    OXIDE
        .get()
        .expect("the oxide client has not been initialized")
        .as_ref()
}

impl Session {
    /// Confirm the Oxide API is reachable and the configured credentials work.
    pub(crate) async fn ping(&self, log: &Logger) -> Result<(), OxideError> {
        self.client.ping().send().await?;
        info!(log, "oxide api reachable"; "project" => &self.project);
        Ok(())
    }

    /// Every instance in the project that this service manages.
    pub(crate) async fn get_instances(
        &self,
    ) -> Result<InstanceMap, OxideError> {
        let instances = self
            .client
            .instance_list()
            .project(self.project.as_str())
            .limit(4096)
            .send()
            .await?
            .items
            .clone();

        let managed = ours(instances.iter().map(|instance| {
            (instance.name.to_string(), instance.id, instance.run_state)
        }));

        // The external address is what somebody needs in order to ssh in, and
        // it is only available per instance rather than from the list.
        let mut map = InstanceMap::new();
        for mut instance in managed {
            let name = instance.oxide_instance_name();
            if instance.oxide_instance.is_some() {
                let external = self.external_ip(&name).await?;
                let internal = self.internal_ip(&name).await?;
                if let Some(oxide) = instance.oxide_instance.as_mut() {
                    oxide.external_ip = external;
                    oxide.internal_ip = internal;
                }
            }
            map.insert_overwrite(instance);
        }

        Ok(map)
    }

    /// The instance's address on the rack's own network.
    ///
    /// The primary interface's, since that is the one every instance has. A
    /// dual-stack interface reports its v4 address: it is what the agent binds
    /// and what a URL can name without bracketing.
    async fn internal_ip(
        &self,
        name: &str,
    ) -> Result<Option<std::net::IpAddr>, OxideError> {
        let interfaces = self
            .client
            .instance_network_interface_list()
            .instance(name)
            .project(self.project.as_str())
            .limit(PAGE_SIZE)
            .send()
            .await?
            .items
            .clone();

        let primary = interfaces
            .iter()
            .find(|interface| interface.primary)
            .or_else(|| interfaces.first());

        Ok(primary.map(|interface| match &interface.ip_stack {
            types::PrivateIpStack::V4(v4) => std::net::IpAddr::V4(v4.ip),
            types::PrivateIpStack::V6(v6) => std::net::IpAddr::V6(v6.ip),
            types::PrivateIpStack::DualStack { v4, .. } => {
                std::net::IpAddr::V4(v4.ip)
            }
        }))
    }

    /// The address an instance can be reached on from outside the rack.
    ///
    /// SNAT addresses are skipped: they carry outbound traffic only, so one
    /// would look like a way in without being one.
    async fn external_ip(
        &self,
        name: &str,
    ) -> Result<Option<std::net::IpAddr>, OxideError> {
        let addresses = self
            .client
            .instance_external_ip_list()
            .instance(name)
            .project(self.project.as_str())
            .send()
            .await?
            .items
            .clone();

        Ok(addresses.iter().find_map(|address| match address {
            types::ExternalIp::Ephemeral { ip, .. }
            | types::ExternalIp::Floating { ip, .. } => Some(*ip),
            types::ExternalIp::Snat { .. } => None,
        }))
    }

    /// Register every environment key the instances about to be created will
    /// reference.
    ///
    /// Once per pass and one at a time, rather than from inside each create.
    /// An environment's three instances share a single key, and creating them
    /// concurrently had all three finding it absent and all three trying to
    /// register it — the one that got there first won, and the other two
    /// failed on a name that now existed, taking their instance creates down
    /// with them.
    ///
    /// Run over every environment on every pass rather than only the ones
    /// being created, because the silo key list is shared by every deployment
    /// on one token and so is not ours alone to rely on. A key somebody else
    /// deleted is put back here; without that the loss is permanent, since an
    /// instance reads its keys once at boot. The cost when nothing is wrong is
    /// one listing and no writes.
    pub(crate) async fn ensure_ssh_keys(
        &self,
        instances: &InstanceMap,
        log: &Logger,
    ) -> Result<(), OxideError> {
        // Collapsed by key name, so an environment is considered once however
        // many of its instances are being created.
        let mut wanted = std::collections::BTreeMap::new();
        for instance in instances.iter() {
            let Some(public_key) = instance.public_key.as_deref() else {
                warn!(log, "environment has no ssh key recorded";
                    "instance" => instance.oxide_instance_name(),
                );
                continue;
            };
            wanted.entry(instance.ssh_key_name()).or_insert((
                instance.user.clone(),
                instance.environment.clone(),
                public_key.to_owned(),
            ));
        }
        if wanted.is_empty() {
            return Ok(());
        }

        let existing = self.ssh_keys().await?;

        for (name, (user, environment, public_key)) in wanted {
            if let Some(registered) = existing.get(&name) {
                if same_public_key(registered, &public_key) {
                    continue;
                }
                // Left by an environment of the same name that was deleted and
                // recreated before its key was reaped. An instance built with
                // it would open to a key nobody has any more.
                info!(log, "replacing a previous environment's ssh key";
                    "key" => &name,
                );
                self.client
                    .current_user_ssh_key_delete()
                    .ssh_key(name.as_str())
                    .send()
                    .await?;
            }

            info!(log, "registering environment ssh key"; "key" => &name);
            let created = self
                .client
                .current_user_ssh_key_create()
                .body(types::SshKeyCreate {
                    name: name.parse().map_err(bad_name)?,
                    description: format!("vw environment {user}/{environment}"),
                    public_key,
                })
                .send()
                .await;

            if let Err(e) = created {
                // Another writer got there between the list and the create.
                // The key being present is the outcome we wanted, so this is
                // not a failure.
                if already_exists(&e) {
                    info!(log, "environment ssh key was already registered";
                        "key" => &name,
                    );
                    continue;
                }
                return Err(e);
            }
        }

        Ok(())
    }

    /// Every ssh key on the silo user this service acts as, by name.
    async fn ssh_keys(
        &self,
    ) -> Result<std::collections::BTreeMap<String, String>, OxideError> {
        let mut found = std::collections::BTreeMap::new();
        let mut keys = self
            .client
            .current_user_ssh_key_list()
            .limit(PAGE_SIZE)
            .stream();
        while let Some(key) = keys.next().await {
            let key = key?;
            found.insert(key.name.to_string(), key.public_key);
        }
        Ok(found)
    }

    /// Delete silo ssh keys belonging to environments that are gone.
    ///
    /// Same reasoning as the disks: nothing else cleans these up, and a key
    /// that opens instances which no longer exist is just clutter in the
    /// silo's key list.
    pub(crate) async fn reap_ssh_keys(
        &self,
        target: &InstanceMap,
        log: &Logger,
    ) -> Result<(), OxideError> {
        // Every key an environment in the db still wants.
        let wanted: std::collections::BTreeSet<String> =
            target.iter().map(|i| i.ssh_key_name()).collect();

        let mut names = Vec::new();
        let mut keys = self
            .client
            .current_user_ssh_key_list()
            .limit(PAGE_SIZE)
            .stream();
        while let Some(key) = keys.next().await {
            let name = key?.name.to_string();
            // Ours by the same prefix rule as everything else, on the key
            // marker: this list belongs to a silo user who may well have keys
            // of their own, and to any number of other vw services.
            if name.starts_with(&format!("{}-", ssh_key_prefix()))
                && !wanted.contains(&name)
            {
                names.push(name);
            }
        }

        for name in names {
            info!(log, "deleting orphaned ssh key"; "key" => &name);
            let deleted = self
                .client
                .current_user_ssh_key_delete()
                .ssh_key(name.as_str())
                .send()
                .await;

            if let Err(e) = deleted {
                if is_inconclusive(&e) {
                    warn!(log, "ssh key delete did not report back";
                        "key" => &name,
                        slog_error_chain::InlineErrorChain::new(&e),
                    );
                    continue;
                }
                return Err(e);
            }
        }

        Ok(())
    }

    /// Delete boot disks belonging to instances nothing wants any more.
    ///
    /// Deleting an instance leaves its boot disk behind, detached, so without
    /// this every environment that goes away costs the rack a disk the size of
    /// [`BOOT_DISK_GIB`] forever.
    ///
    /// Disks carry the same name as the instance they were built for, so the
    /// same rule decides ownership: a disk whose name does not parse as one of
    /// ours is somebody else's and is left alone.
    pub(crate) async fn reap_disks(
        &self,
        target: &InstanceMap,
        log: &Logger,
    ) -> Result<(), OxideError> {
        let mut disks = self
            .client
            .disk_list()
            .project(self.project.as_str())
            .limit(PAGE_SIZE)
            .stream();

        while let Some(disk) = disks.next().await {
            let disk = disk?;
            let name = disk.name.to_string();

            if !reapable(&name, &disk.state, target) {
                continue;
            }

            info!(log, "deleting orphaned boot disk"; "disk" => &name);
            let deleted = self
                .client
                .disk_delete()
                .disk(name.as_str())
                .project(self.project.as_str())
                .send()
                .await;

            if let Err(e) = deleted {
                // As with instances, a delete whose connection died may have
                // gone through. One disk is also no reason to stop reaping the
                // rest, so report and carry on either way.
                if is_inconclusive(&e) {
                    warn!(log, "boot disk delete did not report back";
                        "disk" => &name,
                        slog_error_chain::InlineErrorChain::new(&e),
                    );
                    continue;
                }
                return Err(e);
            }
        }

        Ok(())
    }

    /// Clear the way for instances that are about to be created for the first
    /// time, and report the ones that still have a disk in the way.
    ///
    /// A disk already carrying the name of an instance that has never been
    /// asked for belongs to an earlier environment of the same name, deleted
    /// and recreated before [`Self::reap_disks`] got to it. That pass will not
    /// touch it now, because the name is wanted again, and the create cannot
    /// succeed while it is there.
    ///
    /// `names` must hold only instances with nothing recorded against them.
    /// Once a create has been asked for, a disk by that name may be the one
    /// it is laying down.
    pub(crate) async fn clear_stale_disks(
        &self,
        names: &std::collections::BTreeSet<String>,
        log: &Logger,
    ) -> Result<std::collections::BTreeSet<String>, OxideError> {
        let mut blocked = std::collections::BTreeSet::new();
        if names.is_empty() {
            return Ok(blocked);
        }

        let mut disks = self
            .client
            .disk_list()
            .project(self.project.as_str())
            .limit(PAGE_SIZE)
            .stream();
        while let Some(disk) = disks.next().await {
            let disk = disk?;
            let name = disk.name.to_string();
            if !names.contains(&name) {
                continue;
            }

            if !matches!(disk.state, types::DiskState::Detached) {
                info!(log, "waiting on a previous environment's boot disk";
                    "disk" => &name,
                    "state" => ?disk.state,
                );
                blocked.insert(name);
                continue;
            }

            info!(log, "deleting a previous environment's boot disk";
                "disk" => &name,
            );
            if let Err(e) = self
                .client
                .disk_delete()
                .disk(name.as_str())
                .project(self.project.as_str())
                .send()
                .await
            {
                // Whether it was refused or merely not heard back from, the
                // next pass looks again. Only this instance has to wait.
                warn!(log, "cannot delete a previous environment's boot disk";
                    "disk" => &name,
                    slog_error_chain::InlineErrorChain::new(&e),
                );
                blocked.insert(name);
            }
        }

        Ok(blocked)
    }

    /// Resolve the images an environment's instances should boot from.
    ///
    /// A name given explicitly must exist. A kind left unset resolves to the
    /// newest image of its family, which for the vivado instance means the
    /// newest that carries `toolchain`.
    pub(crate) async fn resolve_images(
        &self,
        toolchain: &Toolchain,
        vivado: Option<&str>,
        helios: Option<&str>,
        artifact: Option<&str>,
    ) -> Result<EnvironmentImages, ImageError> {
        let images = self.image_facts().await?;
        let toolchain = ImageFamily::Toolchain(toolchain.clone());

        Ok(EnvironmentImages {
            vivado: choose_image(&images, &toolchain, vivado)?,
            helios: choose_image(&images, &ImageFamily::Helios, helios)?,
            artifact: choose_image(&images, &ImageFamily::Artifact, artifact)?,
        })
    }

    /// Every visible image, reduced to what this service acts on.
    async fn image_facts(&self) -> Result<Vec<ImageFacts>, ImageError> {
        Ok(self.visible_images().await?.iter().map(facts).collect())
    }

    /// Delete the service's images that nothing is using and nothing would
    /// use, and report both halves of what that came to.
    ///
    /// The whole plan is worked out before the first deletion, so what gets
    /// reported as kept is decided against the same picture of the rack as
    /// what gets deleted — rather than "newest" moving as the list is walked.
    /// See [`plan_recycle`] for what spares an image.
    ///
    /// A `dry_run` pass does everything except the deleting, and says so in
    /// the report.
    ///
    /// One image failing to delete does not stop the pass: the images are
    /// independent of each other, and stopping would leave the caller with a
    /// report claiming deletions that came after the failure. A failed
    /// deletion is logged and the image is reported as neither deleted nor
    /// kept, which is the truth — it is still there, and not because anything
    /// spared it.
    pub(crate) async fn recycle_images(
        &self,
        in_use: &std::collections::BTreeMap<uuid::Uuid, Vec<String>>,
        dry_run: bool,
        log: &Logger,
    ) -> Result<RecyclePlan, ImageError> {
        let images = self.image_facts().await?;
        let mut plan = plan_recycle(&images, in_use);

        if dry_run {
            return Ok(plan);
        }

        let mut deleted = Vec::with_capacity(plan.delete.len());
        for image in plan.delete {
            // By name rather than id: the delete endpoint takes either, and a
            // name is what the log and the report are in terms of.
            let result = self
                .client
                .image_delete()
                .image(image.name.as_str())
                .project(self.project.as_str())
                .send()
                .await;
            match result {
                Ok(_) => {
                    info!(log, "recycled an image";
                        "image" => &image.name,
                        "id" => %image.id,
                    );
                    deleted.push(image);
                }
                Err(e) => warn!(log, "cannot delete an image";
                    "image" => &image.name,
                    "id" => %image.id,
                    slog_error_chain::InlineErrorChain::new(&e),
                ),
            }
        }
        plan.delete = deleted;

        Ok(plan)
    }

    /// Every image this deployment may boot: its own project's, and nothing
    /// else.
    ///
    /// Deliberately not the silo's as well. Images carry no prefix of ours to
    /// go on — they are named for the kind they boot, `vw-vivado-*` and the
    /// rest, by whoever built them, with nothing in the name to say which
    /// deployment they belong to. The project is the only thing that says.
    ///
    /// And they are not interchangeable: an image carries the vw-agent this
    /// service talks to, and a deployment exists precisely so that side of the
    /// API is free to differ from another's. Booting the wrong one does not
    /// fail when the environment is created — it comes up and answers the wrong
    /// protocol.
    ///
    /// A silo image is visible from every project, so from here the silo is
    /// exactly the set of images somebody else published. Since a kind left
    /// unnamed resolves to the *newest* match, another deployment's image
    /// promoted to the silo would not merely be visible to an environment here,
    /// it would be what that environment booted. Skipping the silo list makes
    /// this deployment's project the complete and only account of what it can
    /// boot.
    async fn visible_images(&self) -> Result<Vec<types::Image>, ImageError> {
        let mut images = Vec::new();

        let mut project = self
            .client
            .image_list()
            .project(self.project.as_str())
            .limit(PAGE_SIZE)
            .stream();
        while let Some(image) = project.next().await {
            images.push(image?);
        }

        Ok(images)
    }
    pub(crate) async fn create_instance(
        &self,
        instance: &UserInstance,
        log: &Logger,
    ) -> Result<(), OxideError> {
        let name = instance.oxide_instance_name();

        let Some(image) = instance.image.as_ref() else {
            warn!(log, "cannot create instance without an image";
                "instance" => &name,
            );
            return Ok(());
        };

        // The boot disk is created along with the instance and is what the image
        // is laid down on.
        let boot_disk = types::InstanceDiskAttachment::Create {
            description: format!("vw {} boot disk", instance.kind),
            disk_backend: types::DiskBackend::Distributed(
                types::DiskSource::Image {
                    image_id: image.id,
                    read_only: false,
                },
            ),
            name: name.parse().map_err(bad_name)?,
            size: types::ByteCount(BOOT_DISK_GIB * 1024 * 1024 * 1024),
        };

        let shape = instance.kind.shape();

        // Registered once per pass by `ensure_ssh_keys`, before any of this
        // environment's instances are created.
        let key_name = instance
            .public_key
            .as_ref()
            .map(|_| instance.ssh_key_name());

        let body = types::InstanceCreate {
            name: name.parse().map_err(bad_name)?,
            description: format!(
                "vw {} instance for {}/{}",
                instance.kind, instance.user, instance.environment
            ),
            hostname: instance.hostname().parse().map_err(bad_name)?,
            ncpus: types::InstanceCpuCount(shape.vcpus),
            memory: types::ByteCount(shape.memory_gib * 1024 * 1024 * 1024),
            boot_disk: Some(boot_disk),
            // Instances are reachable from outside the rack so that the vw client
            // and its source-sync daemon can talk to them directly.
            external_ips: vec![types::ExternalIpCreate::Ephemeral {
                pool_selector: types::PoolSelector::Auto { ip_version: None },
            }],
            start: true,
            // Attached by name. Without this the instance comes up with no
            // way in.
            ssh_public_keys: Some(
                key_name
                    .iter()
                    .map(|name| {
                        types::NameOrId::Name(
                            name.parse().expect("a name we built ourselves"),
                        )
                    })
                    .collect(),
            ),
            ..default_instance_create()
        };

        info!(log, "creating instance";
            "instance" => &name,
            "image" => &image.name,
            "ssh_key" => key_name.as_deref().unwrap_or("none"),
            "vcpus" => shape.vcpus,
            "memory_gib" => shape.memory_gib,
        );
        self.client
            .instance_create()
            .project(self.project.as_str())
            .body(body)
            .send()
            .await?;

        Ok(())
    }

    pub(crate) async fn delete_instance(
        &self,
        instance: &UserInstance,
        log: &Logger,
    ) -> Result<(), OxideError> {
        let name = instance.oxide_instance_name();

        // An instance has to be stopped before the control plane will delete it.
        // Stopping one that is already stopping or stopped is harmless, so the
        // only states worth acting on are the ones that are still running.
        if instance.is_running_or_starting() {
            info!(log, "stopping instance before delete"; "instance" => &name);
            self.client
                .instance_stop()
                .instance(name.as_str())
                .project(self.project.as_str())
                .send()
                .await?;
            // The stop is not instantaneous. Leave the delete for a later pass
            // rather than blocking this one waiting for the state to settle.
            return Ok(());
        }
        if !instance.is_stopped() {
            // Still on its way down, or in a state the control plane will not let
            // us delete from. Try again next pass.
            return Ok(());
        }

        info!(log, "deleting instance"; "instance" => &name);
        self.client
            .instance_delete()
            .instance(name.as_str())
            .project(self.project.as_str())
            .send()
            .await?;

        Ok(())
    }

    pub(crate) async fn ensure_instance_running(
        &self,
        instance: &UserInstance,
        log: &Logger,
    ) -> Result<(), OxideError> {
        match run_action(instance) {
            RunAction::Create => self.create_instance(instance, log).await,
            RunAction::Wait => Ok(()),
            RunAction::Start => {
                let name = instance.oxide_instance_name();
                info!(log, "starting instance"; "instance" => &name);
                self.client
                    .instance_start()
                    .instance(name.as_str())
                    .project(self.project.as_str())
                    .send()
                    .await?;
                Ok(())
            }
        }
    }
}

/// Narrow a project's instances down to the ones this service manages.
///
/// NOTE the Oxide Cloud Computer does not have tags, so we need to encode
/// vw instance semantics in names. The format is
///
///   {prefix}-{user name}-{env name}-{instance kind}
///
/// where instance kind is currently one of vivado, helios or artifact, and
/// the prefix is this deployment's — see [`instance_prefix`]. An instance
/// carrying the other deployment's prefix is somebody else's by exactly the
/// same rule as one carrying no prefix of ours at all.
///
/// This is the only thing standing between a reconciler pass and somebody
/// else's instances: the project holds more than ours, and an instance that
/// does not parse back out to the shape above is dropped here rather than
/// carried forward as an instance with no target — which is what a pass
/// deletes. Nothing downstream re-checks, so the filter has to be right here.
fn ours(
    instances: impl IntoIterator<Item = (String, uuid::Uuid, types::InstanceState)>,
) -> InstanceMap {
    let mut map = InstanceMap::new();
    for (name, id, state) in instances {
        let Some(mut instance) = parse_instance_name(&name) else {
            continue;
        };
        instance.oxide_instance = Some(OxideInstance {
            id: Some(id),
            state,
            // Filled in per instance by the caller; the list does not carry
            // addresses.
            external_ip: None,
            internal_ip: None,
        });
        // Two Oxide instances cannot share a name, so this cannot collide.
        map.insert_overwrite(instance);
    }
    map
}

/// What a pass should do with an instance it wants running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunAction {
    /// Not on the rack. Make it.
    Create,
    /// Up, on its way up, or on its way down. Leave it for a later pass.
    Wait,
    /// Settled and stopped. Start it.
    Start,
}

/// Decide what to do with an instance, separately from doing it.
///
/// Split out because the first branch is easy to get subtly wrong and
/// impossible to notice: `oxide_instance` holds both what the rack reported
/// and the marker written when a create is asked for, and reading the marker
/// as an existing instance makes every pass skip the create, report success,
/// and build nothing.
pub(crate) fn run_action(instance: &UserInstance) -> RunAction {
    // Nothing on the rack yet, so there is nothing to start.
    if !instance.exists_on_rack() {
        return RunAction::Create;
    }
    // Starting an instance that is mid-transition is at best a no-op and at
    // worst an error.
    if instance.is_running_or_starting() {
        return RunAction::Wait;
    }
    // Anything still shutting down is picked up once it has settled; only a
    // fully stopped instance can be started.
    if !instance.is_stopped() {
        return RunAction::Wait;
    }
    RunAction::Start
}

/// Whether the control plane refused a create because the thing is already
/// there.
///
/// Two writers racing on the same name is not a failure when the name existing
/// is exactly the outcome wanted. Matched on the control plane's own error
/// code rather than the status, which is a plain `400 Bad Request` and would
/// otherwise swallow genuinely malformed requests:
///
/// ```text
/// status: 400 Bad Request; value: Error { error_code: Some("ObjectAlreadyExists"),
/// message: "already exists: ssh-key \"vwsvc-test-rcgoodfellow-darmok\"", .. }
/// ```
fn already_exists(error: &OxideError) -> bool {
    match error {
        Error::ErrorResponse(response) => {
            response.error_code.as_deref() == Some("ObjectAlreadyExists")
        }
        _ => false,
    }
}

/// Whether two OpenSSH public keys are the same key.
///
/// The type and the key itself, leaving out the trailing comment and any
/// surrounding whitespace: neither changes what the key opens.
fn same_public_key(a: &str, b: &str) -> bool {
    a.split_whitespace()
        .take(2)
        .eq(b.split_whitespace().take(2))
}

/// Whether an error leaves the outcome of a request genuinely unknown.
///
/// A request whose connection died on the way to or from the rack may well
/// have been carried out anyway — the control plane takes longer to delete an
/// instance than something in the path is willing to hold a connection open
/// for, so the work happens and the answer never arrives. Treating that as a
/// failure is wrong twice over: it reports a problem where there is none, and
/// it abandons the rest of the pass over something the next pass will see the
/// truth about.
///
/// A response that did arrive is a different matter. If the control plane said
/// no, it meant it.
///
/// The match is written out rather than using a wildcard so that a new variant
/// in the client has to be classified rather than silently assumed benign.
pub(crate) fn is_inconclusive(error: &OxideError) -> bool {
    match error {
        // Nothing came back, so the request's fate is unknown.
        Error::CommunicationError(_)
        | Error::ResponseBodyError(_)
        | Error::InvalidUpgrade(_) => true,

        // The rack answered. Whatever it said, it is the truth.
        Error::ErrorResponse(_)
        | Error::UnexpectedResponse(_)
        | Error::InvalidResponsePayload(_, _)
        // Ours to fix, and retrying will not help.
        | Error::InvalidRequest(_)
        | Error::Custom(_) => false,
    }
}

/// Whether a disk should be deleted on this pass.
///
/// Three things all have to hold, and the first is the one that matters: the
/// project holds disks belonging to other people's instances, and deleting one
/// of those destroys work this service never created.
fn reapable(
    name: &str,
    state: &types::DiskState,
    target: &InstanceMap,
) -> bool {
    // Ours, by the same naming rule the instances use.
    parse_instance_name(name).is_some()
        // Not wanted. This also covers the window during creation, when the
        // disk exists before the instance it belongs to does.
        && target.get(name).is_none()
        // Deletable. Anything still attached belongs to an instance on its way
        // out, and a later pass gets it once the control plane has finished.
        && matches!(state, types::DiskState::Detached)
}

/// Recover the environment an Oxide instance belongs to from its name.
///
/// Returns `None` for anything that is not one of ours.
///
/// Parsed from the right, because the username is the one field that may
/// contain a `-`: Github hands out names like `foo-bar` and we do not get to
/// choose them. The kind and the environment name are both guaranteed
/// hyphen-free — the kind by being one of a fixed set, the environment name by
/// [`crate::reconciler::validate_environment_name`] — so whatever sits between
/// the prefix and those two is the user, hyphens and all.
pub(crate) fn parse_instance_name(name: &str) -> Option<UserInstance> {
    parse_named(instance_prefix(), name)
}

/// [`parse_instance_name`], against a prefix given explicitly.
///
/// Split out so that both deployments' rules can be exercised in one process:
/// the prefix actually in force is a `OnceLock` that a test has no business
/// setting, and the property worth testing is that neither prefix accepts the
/// other's names.
fn parse_named(prefix: &str, name: &str) -> Option<UserInstance> {
    let rest = name.strip_prefix(prefix)?.strip_prefix('-')?;

    let (rest, kind) = rest.rsplit_once('-')?;
    let kind = kind.parse().ok()?;
    let (user, environment) = rest.rsplit_once('-')?;

    if user.is_empty() || environment.is_empty() {
        return None;
    }

    Some(UserInstance {
        user: user.to_owned(),
        environment: environment.to_owned(),
        kind,
        // The image an existing instance was built from, and the key it was
        // given, are recorded in the db rather than recoverable from the
        // instance itself.
        image: None,
        public_key: None,
        oxide_instance: None,
    })
}

/// Images that are successive builds of the same thing, so that the newest of
/// them stands in for the rest.
///
/// An environment that does not name an image gets the newest of the family it
/// needs. Each toolchain release is a family of its own: a new build of one
/// supersedes the last build of that release, and says nothing about any
/// other release.
///
/// These are vw's own images, built by `vw-cloud-images`, each of which has an
/// agent already installed and enabled. A stock OS image will boot and answer
/// ssh, but nothing will ever reach it through this service.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ImageFamily {
    Toolchain(Toolchain),
    Helios,
    Artifact,
}

impl ImageFamily {
    /// The family an image belongs to, or `None` for one that is not ours.
    ///
    /// The names are an interface with `vw-cloud-images`, which publishes
    /// them. See [`Toolchain::of_image`] for the toolchain half of it.
    fn of(image: &str) -> Option<Self> {
        if image.starts_with("vw-helios-") {
            Some(Self::Helios)
        } else if image.starts_with("vw-artifact-") {
            Some(Self::Artifact)
        } else {
            Toolchain::of_image(image).map(Self::Toolchain)
        }
    }
}

impl std::fmt::Display for ImageFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Toolchain(toolchain) => write!(f, "{toolchain}"),
            Self::Helios => f.write_str("helios"),
            Self::Artifact => f.write_str("artifact"),
        }
    }
}

/// Pick an image from `family`, either the one named or the newest.
fn choose_image(
    images: &[ImageFacts],
    family: &ImageFamily,
    requested: Option<&str>,
) -> Result<ImageRef, ImageError> {
    if let Some(name) = requested {
        // Somebody trying out an image called whatever they like is taken at
        // their word about what is on it. One whose name says is not.
        if let (ImageFamily::Toolchain(wanted), Some(carries)) =
            (family, Toolchain::of_image(name))
        {
            if carries != *wanted {
                return Err(ImageError::WrongToolchain {
                    image: name.to_owned(),
                    carries,
                    wanted: wanted.clone(),
                });
            }
        }
        return images
            .iter()
            .find(|image| image.name == name)
            .map(ImageFacts::as_ref)
            .ok_or_else(|| ImageError::NoSuchImage(name.to_owned()));
    }

    // Newest by creation time rather than by the date in the name: the
    // timestamp is authoritative and always present, whereas the name suffix
    // is a convention.
    images
        .iter()
        .filter(|image| ImageFamily::of(&image.name).as_ref() == Some(family))
        .max_by_key(|image| image.created)
        .map(ImageFacts::as_ref)
        .ok_or_else(|| match family {
            ImageFamily::Toolchain(wanted) => ImageError::NoToolchainImage {
                wanted: wanted.clone(),
                available: images
                    .iter()
                    .filter_map(|image| Toolchain::of_image(&image.name))
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            },
            other => ImageError::NoMatchingImage(other.clone()),
        })
}

/// The facts about an image that this service acts on.
///
/// A narrow view of [`types::Image`], and the only description of an image
/// that resolution and recycling both work from — so what "the newest image
/// of a kind" means cannot come apart between the code that boots one and the
/// code that deletes one. Cheap to build in a test, which is the other half
/// of why it exists.
#[derive(Debug, Clone)]
pub(crate) struct ImageFacts {
    pub(crate) id: uuid::Uuid,
    pub(crate) name: String,
    /// Whether the image lives in this service's project rather than being
    /// published to the whole silo.
    pub(crate) in_project: bool,
    pub(crate) created: chrono::DateTime<chrono::Utc>,
}

impl ImageFacts {
    fn as_ref(&self) -> ImageRef {
        ImageRef {
            id: self.id,
            name: self.name.clone(),
        }
    }
}

/// What a recycle pass should do, worked out before anything is deleted.
#[derive(Debug, Default)]
pub(crate) struct RecyclePlan {
    pub(crate) delete: Vec<RecycledImage>,
    pub(crate) keep: Vec<KeptImage>,
}

/// Decide which images a recycle pass may delete.
///
/// Deleting an image cannot be undone and the images take the better part of
/// an hour to rebuild, so this is written as four reasons to spare one rather
/// than one reason to remove it. An image survives if any of them holds:
///
/// - it is not one of ours — its name puts it in no [`ImageFamily`] — so the
///   rack's base images are never this service's to reclaim;
/// - it is not in this service's project: a silo-scoped image is shared with
///   everyone, and who else boots it is not a question answerable from here;
/// - it is the newest of its family, decided by asking [`choose_image`]
///   rather than by a second implementation of "newest" that could drift from
///   it, so what an environment created a moment from now would boot is
///   exactly what cannot be taken away — for every toolchain release there is
///   an image of, since a workspace may ask for any of them;
/// - an environment names it, however old it is and however many newer
///   images of its family exist.
///
/// `in_use` maps an image id to the environments booting it, as `user/name`.
pub(crate) fn plan_recycle(
    images: &[ImageFacts],
    in_use: &std::collections::BTreeMap<uuid::Uuid, Vec<String>>,
) -> RecyclePlan {
    // Asked of the function that answers it when an environment is created,
    // over the same images, so the two cannot disagree about which image is
    // the newest of a family. The families are whichever ones the images
    // themselves belong to, so a release this code has never heard of is
    // protected like any other.
    let latest: std::collections::BTreeSet<uuid::Uuid> = images
        .iter()
        .filter_map(|image| ImageFamily::of(&image.name))
        .collect::<std::collections::BTreeSet<_>>()
        .iter()
        .filter_map(|family| choose_image(images, family, None).ok())
        .map(|image| image.id)
        .collect();

    let mut plan = RecyclePlan::default();
    for image in images {
        // Not named like one of ours, or not ours to reach: skipped rather
        // than reported, since a rack's image list is mostly this and burying
        // the few images the pass is about in it helps nobody.
        if ImageFamily::of(&image.name).is_none() || !image.in_project {
            continue;
        }

        let is_latest = latest.contains(&image.id);
        let used_by = in_use.get(&image.id).cloned().unwrap_or_default();
        if is_latest || !used_by.is_empty() {
            plan.keep.push(KeptImage {
                id: image.id,
                name: image.name.clone(),
                latest: is_latest,
                used_by,
            });
        } else {
            plan.delete.push(RecycledImage {
                id: image.id,
                name: image.name.clone(),
            });
        }
    }
    plan
}

fn facts(image: &types::Image) -> ImageFacts {
    ImageFacts {
        id: image.id,
        name: image.name.to_string(),
        in_project: image.project_id.is_some(),
        created: image.time_created,
    }
}

/// The fields of an `InstanceCreate` the reconciler does not set.
fn default_instance_create() -> types::InstanceCreate {
    types::InstanceCreate {
        anti_affinity_groups: Vec::new(),
        auto_restart_policy: None,
        boot_disk: None,
        cpu_platform: None,
        description: String::new(),
        disks: Vec::new(),
        enable_jumbo_frames: false,
        external_ips: Vec::new(),
        hostname: "placeholder".parse().expect("valid hostname"),
        memory: types::ByteCount(0),
        multicast_groups: Vec::new(),
        name: "placeholder".parse().expect("valid instance name"),
        ncpus: types::InstanceCpuCount(0),
        network_interfaces:
            types::InstanceNetworkInterfaceAttachment::DefaultIpv4,
        ssh_public_keys: None,
        start: true,
        user_data: String::new(),
    }
}

/// An instance name the control plane will not accept.
///
/// User and environment names are validated on the way in, so reaching this
/// means the naming scheme itself is wrong rather than the caller's input.
fn bad_name(e: impl std::fmt::Display) -> OxideError {
    OxideError::InvalidRequest(format!("invalid instance name: {e}"))
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::reconciler::InstanceKind;
    use uuid::Uuid;

    fn listed(name: &str) -> (String, Uuid, types::InstanceState) {
        (
            name.to_owned(),
            Uuid::new_v4(),
            types::InstanceState::Running,
        )
    }

    #[test]
    fn only_instances_we_named_are_managed() {
        // A realistic project: ours mixed in with everything else that
        // happens to live there. Only ours may come out the other side,
        // because whatever does is a candidate for deletion.
        let map = ours([
            listed("vwsvc-test-ferris-alpha-vivado"),
            listed("vwsvc-test-ferris-alpha-helios"),
            listed("vwsvc-test-foo-bar-beta-artifact"),
            // Not ours, and deleting any of these would be somebody's bad day.
            listed("build-runner-3"),
            listed("gimlet-dev"),
            listed("vwsvc"),
            listed("vwsvc-test-ferris"),
            listed("vwsvc-test-ferris-alpha"),
            listed("vwsvc-test-ferris-alpha-mystery"),
            listed("notvwsvc-test-ferris-alpha-vivado"),
            listed("vwsvctest-ferris-alpha-vivado"),
        ]);

        let mut names: Vec<String> =
            map.iter().map(|i| i.oxide_instance_name()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "vwsvc-test-ferris-alpha-helios",
                "vwsvc-test-ferris-alpha-vivado",
                "vwsvc-test-foo-bar-beta-artifact",
            ]
        );
    }

    #[test]
    fn a_managed_instance_keeps_its_identity_and_state() {
        let id = Uuid::new_v4();
        let map = ours([(
            String::from("vwsvc-test-foo-bar-alpha-vivado"),
            id,
            types::InstanceState::Stopped,
        )]);

        let instance = map.iter().next().expect("one instance");
        assert_eq!(instance.user, "foo-bar");
        assert_eq!(instance.environment, "alpha");
        assert_eq!(instance.kind, InstanceKind::Vivado);

        // The name has to reconstruct exactly, because that is what a delete
        // is aimed at. A lossy round trip would target the wrong instance.
        assert_eq!(
            instance.oxide_instance_name(),
            "vwsvc-test-foo-bar-alpha-vivado"
        );

        let oxide = instance.oxide_instance.as_ref().expect("carries state");
        assert_eq!(oxide.id, Some(id));
        assert_eq!(oxide.state, types::InstanceState::Stopped);
    }

    /// A target map holding exactly the named instances.
    fn wanted(names: &[&str]) -> InstanceMap {
        let mut map = InstanceMap::new();
        for name in names {
            map.insert_overwrite(
                parse_instance_name(name).expect("a well formed name"),
            );
        }
        map
    }

    #[test]
    fn only_our_disks_are_ever_reaped() {
        // Names taken from a real project: ours alongside boot disks that
        // belong to instances this service knows nothing about. Reaping one of
        // those would destroy somebody else's machine.
        let target = wanted(&[]);
        for theirs in [
            "katie-test-redhawk-dev-20260724035113-48889b",
            "rhbs-noble-cloud-a6640b",
            "vhdl-sim-jammy-server-6c074e",
        ] {
            assert!(
                !reapable(theirs, &types::DiskState::Detached, &target),
                "'{theirs}' is not ours and must be left alone",
            );
        }

        for ours in [
            "vwsvc-test-rcgoodfellow-darmok-vivado",
            "vwsvc-test-rcgoodfellow-darmok-helios",
            "vwsvc-test-rcgoodfellow-darmok-artifact",
        ] {
            assert!(
                reapable(ours, &types::DiskState::Detached, &target),
                "'{ours}' is ours, unwanted and detached, so it should go",
            );
        }
    }

    #[test]
    fn a_public_key_is_compared_without_its_comment() {
        assert!(same_public_key("ssh-ed25519 AAAA vw", "ssh-ed25519 AAAA\n"));
        assert!(!same_public_key(
            "ssh-ed25519 AAAA vw",
            "ssh-ed25519 BBBB vw"
        ));
    }

    #[test]
    fn a_disk_its_environment_still_wants_is_kept() {
        let target = wanted(&["vwsvc-test-rcgoodfellow-darmok-vivado"]);

        assert!(!reapable(
            "vwsvc-test-rcgoodfellow-darmok-vivado",
            &types::DiskState::Detached,
            &target,
        ));
        // A sibling whose environment was deleted is still fair game.
        assert!(reapable(
            "vwsvc-test-rcgoodfellow-darmok-helios",
            &types::DiskState::Detached,
            &target,
        ));
    }

    #[test]
    fn a_disk_still_in_use_is_left_for_a_later_pass() {
        let target = wanted(&[]);
        let name = "vwsvc-test-rcgoodfellow-darmok-vivado";
        let instance = Uuid::new_v4();

        // Only a detached disk can be deleted; the rest are mid-transition.
        for busy in [
            types::DiskState::Attached(instance),
            types::DiskState::Attaching(instance),
            types::DiskState::Detaching(instance),
            types::DiskState::Creating,
            types::DiskState::Finalizing,
        ] {
            assert!(
                !reapable(name, &busy, &target),
                "a disk in {busy:?} cannot be deleted yet",
            );
        }
    }

    #[test]
    fn a_request_that_never_answered_is_not_a_failure() {
        // The rack takes longer to delete an instance than something in the
        // path will hold a connection open for, so the work happens and the
        // answer never arrives. Calling that a failure reports a problem that
        // is not there and abandons the rest of the pass.
        //
        // `reqwest::Error` has no public constructor, so the transport
        // variants cannot be built here; `is_inconclusive` matches every
        // variant explicitly instead, which makes the compiler insist that any
        // new one gets classified. What is testable is the other side of the
        // rule: an answer that did arrive is always conclusive.
        assert!(!is_inconclusive(&OxideError::InvalidRequest(
            "malformed".into()
        )));
        assert!(!is_inconclusive(&OxideError::Custom("nope".into())));
    }

    #[test]
    fn a_name_that_is_already_taken_is_not_a_failure() {
        // An environment's three instances share one ssh key, and two writers
        // racing to register it is not a problem when all that was wanted is
        // for it to exist. Matched on the control plane's error code rather
        // than the status, which is a plain 400 that a malformed request also
        // carries — as the other two cases here check.
        assert!(!already_exists(&OxideError::InvalidRequest("bad".into())));
        assert!(!already_exists(&OxideError::Custom("nope".into())));
    }

    fn recorded(state: Option<types::InstanceState>) -> UserInstance {
        let mut instance =
            parse_instance_name("vwsvc-test-ferris-alpha-vivado")
                .expect("a well formed name");
        instance.oxide_instance = state.map(|state| OxideInstance {
            id: Some(Uuid::new_v4()),
            state,
            external_ip: None,
            internal_ip: None,
        });
        instance
    }

    #[test]
    fn an_instance_the_rack_has_not_got_is_created() {
        // Nothing recorded at all.
        assert_eq!(run_action(&recorded(None)), RunAction::Create);

        // And the case that actually bit: this service's own marker for a
        // create it asked for. It carries `Creating`, so anything treating it
        // as a live instance decides it is already on its way up and never
        // builds it — every pass, without an error to show for it.
        let mut pending = recorded(None);
        pending.oxide_instance = Some(OxideInstance {
            id: None,
            state: types::InstanceState::Creating,
            external_ip: None,
            internal_ip: None,
        });
        assert_eq!(run_action(&pending), RunAction::Create);
    }

    #[test]
    fn an_instance_in_motion_is_left_alone() {
        for state in [
            types::InstanceState::Creating,
            types::InstanceState::Starting,
            types::InstanceState::Running,
            types::InstanceState::Rebooting,
            types::InstanceState::Migrating,
            types::InstanceState::Repairing,
            types::InstanceState::Stopping,
        ] {
            assert_eq!(
                run_action(&recorded(Some(state))),
                RunAction::Wait,
                "{state} needs no action",
            );
        }
    }

    #[test]
    fn a_stopped_instance_is_started() {
        assert_eq!(
            run_action(&recorded(Some(types::InstanceState::Stopped))),
            RunAction::Start,
        );
    }

    #[test]
    fn an_instance_names_itself_after_its_kind_and_environment() {
        // The Oxide instance name has to be unique project-wide and so drags
        // the owner and a prefix along; the shell prompt does not need any of
        // it.
        for (kind, expected) in [
            (InstanceKind::Vivado, "vivado-darmok"),
            (InstanceKind::Helios, "helios-darmok"),
            (InstanceKind::Artifact, "artifact-darmok"),
        ] {
            let mut instance =
                parse_instance_name("vwsvc-test-rcgoodfellow-darmok-vivado")
                    .expect("a well formed name");
            instance.kind = kind;

            assert_eq!(instance.hostname(), expected);
            // No dot: cloud-init would read one as an FQDN separator and keep
            // only the first label, dropping the environment from the name the
            // box calls itself.
            assert!(
                !expected.contains('.'),
                "{expected} would be truncated to its first label",
            );
            // And the control plane has to accept it, which is the part a
            // typo would only reveal at create time.
            assert!(
                expected.parse::<types::Hostname>().is_ok(),
                "{expected} is not a hostname the control plane will take",
            );
        }
    }

    #[test]
    fn a_hyphenated_owner_does_not_reach_the_hostname() {
        // Github names may carry hyphens, which are fine in a hostname label
        // but would put the owner into a name nobody inside the environment
        // needs to read.
        let instance = parse_instance_name("vwsvc-test-foo-bar-darmok-vivado")
            .expect("a well formed name");
        assert_eq!(instance.user, "foo-bar");
        assert_eq!(instance.hostname(), "vivado-darmok");
    }

    /// Deployment names that have to stay out of each other's way. The last
    /// two are the pair the hyphen rule exists for: `prodwest` is `prod`
    /// followed by a word, and is only safe because it cannot be spelled
    /// `prod-west`.
    const DEPLOYMENTS: [&str; 4] = ["prod", "beta", "acme2", "prodwest"];

    /// Every name a deployment might put in its project.
    fn objects(deployment: &str) -> Vec<String> {
        let prefix = deployment_prefix(deployment);
        [
            // Instances, and the boot disks that take their names.
            "ferris-alpha-vivado",
            "ferris-alpha-helios",
            "ferris-alpha-artifact",
            "foo-bar-darmok-vivado",
        ]
        .iter()
        .map(|suffix| format!("{prefix}-{suffix}"))
        .collect()
    }

    /// And every silo ssh key it might register, which carry no kind and sit
    /// under a marker of their own.
    fn ssh_keys(deployment: &str) -> Vec<String> {
        let prefix = deployment_key_prefix(deployment);
        ["ferris-alpha", "foo-bar-darmok"]
            .iter()
            .map(|suffix| format!("{prefix}-{suffix}"))
            .collect()
    }

    #[test]
    fn every_deployment_name_is_one_this_service_would_accept() {
        // The rest of these tests only mean anything about deployments that
        // could exist.
        for name in DEPLOYMENTS {
            assert!(
                validate_deployment_name(name).is_ok(),
                "{name} should be a usable deployment name",
            );
        }
    }

    #[test]
    fn no_deployment_claims_anothers_instances() {
        // Instances and disks are claimed by parsing, so this is the rule
        // `ours` and `reapable` come down to. A name the wrong deployment
        // parses is a name it will delete.
        for mine in DEPLOYMENTS {
            let prefix = deployment_prefix(mine);
            for theirs in DEPLOYMENTS.iter().filter(|d| **d != mine) {
                for name in objects(theirs) {
                    assert!(
                        parse_named(&prefix, &name).is_none(),
                        "{mine} claimed {name}",
                    );
                }
            }
            for name in objects(mine) {
                // Only the four-field names are instances; the two-field ssh
                // key names are not meant to parse either way.
                if name.ends_with("-vivado")
                    || name.ends_with("-helios")
                    || name.ends_with("-artifact")
                {
                    assert!(
                        parse_named(&prefix, &name).is_some(),
                        "{mine} disowned {name}",
                    );
                }
            }
        }
    }

    #[test]
    fn no_deployment_reaps_anothers_ssh_keys() {
        // `reap_ssh_keys` decides ownership with `starts_with("{prefix}-")`
        // rather than by parsing, because a key name is
        // `{prefix}-{user}-{env}` and the user may contain hyphens. Same
        // disjointness, different rule, so it gets its own test -- and this is
        // the one that matters most, since the silo key list is not scoped by
        // project and is therefore shared by every deployment on one token.
        for mine in DEPLOYMENTS {
            let owned = format!("{}-", deployment_key_prefix(mine));
            for theirs in DEPLOYMENTS.iter().filter(|d| **d != mine) {
                for name in ssh_keys(theirs) {
                    assert!(
                        !name.starts_with(&owned),
                        "{mine} would reap {name}",
                    );
                }
            }
        }
    }

    /// The case the hyphen rule cannot cover, and the reason ssh keys are
    /// named apart from everything else.
    ///
    /// Before deployments had names a service's prefix was the bare marker,
    /// and it reaps every silo key starting `vwsvc-` that its own database
    /// does not want. Nothing here can change that rule: it is compiled into a
    /// binary still running in front of a production build service that cannot
    /// be touched. What this code can do is name its keys where that rule is
    /// not looking.
    ///
    /// This cost a developer three unreachable instances twice over, so it is
    /// asserted for every deployment name rather than argued about.
    #[test]
    fn a_service_predating_deployment_names_cannot_see_our_keys() {
        let legacy = format!("{OBJECT_MARKER}-");
        for deployment in DEPLOYMENTS {
            for name in ssh_keys(deployment) {
                assert!(
                    !name.starts_with(&legacy),
                    "{name} is a key a pre-naming service would delete",
                );
            }
        }
    }

    /// The two markers cannot be confused for one another by a rule that only
    /// ever sees a string, in either direction.
    #[test]
    fn the_two_markers_do_not_overlap() {
        for deployment in DEPLOYMENTS {
            let keys = format!("{}-", deployment_key_prefix(deployment));
            let rest = format!("{}-", deployment_prefix(deployment));
            for name in objects(deployment) {
                assert!(!name.starts_with(&keys), "{name} reads as a key");
            }
            for name in ssh_keys(deployment) {
                assert!(
                    !name.starts_with(&rest),
                    "{name} reads as an instance",
                );
            }
        }
    }

    #[test]
    fn a_hyphen_in_a_deployment_name_is_what_would_break_this() {
        // The whole disjointness argument rests on the hyphen rule. Spelled
        // `prod-west`, this deployment's objects would start with `vwsvc-prod-`
        // and be production's to parse -- as user `west-ferris` in environment
        // `alpha`, which is not in production's database, so production would
        // delete the instance and reap its disk and key.
        let hyphenated = "vwsvc-prod-west-ferris-alpha-vivado";
        let prod = deployment_prefix("prod");
        let claimed =
            parse_named(&prod, hyphenated).expect("prod parses this name");
        assert_eq!(claimed.user, "west-ferris");
        assert_eq!(claimed.environment, "alpha");

        // Which is why the name cannot be spelled that way at all.
        assert!(validate_deployment_name("prod-west").is_err());
    }

    #[test]
    fn the_service_host_is_not_mistaken_for_an_environment_instance() {
        // vw-svc runs on an instance in the same project it reconciles, named
        // for the commit it was deployed from. It is safe only because
        // `vw-svc-` is not `vwsvc-`, which is one character of margin -- and
        // `reapable` gates on this same parse, so a name that slipped through
        // would cost the service its own boot disk.
        for deployment in DEPLOYMENTS {
            let prefix = deployment_prefix(deployment);
            for name in [
                "vw-svc-e6f562be",
                "vw-svc-prod-e6f562be",
                "vw-svc-e6f562be-boot",
            ] {
                assert!(
                    parse_named(&prefix, name).is_none(),
                    "{deployment} claimed the service host {name}",
                );
            }
        }
    }

    #[test]
    fn a_test_deployment_is_what_an_uninitialized_prefix_means() {
        // The rest of this module's tests parse against the global, which no
        // test sets. They are all asking about that deployment, and this is
        // why.
        assert_eq!(instance_prefix(), deployment_prefix(TEST_DEPLOYMENT));
    }
}

#[cfg(test)]
mod recycle_test {
    use super::*;
    use std::collections::BTreeMap;
    use uuid::Uuid;
    use vw_api_types_versions::latest::ToolchainName;

    /// An image in this service's project, `minutes` after the epoch.
    fn ours(name: &str, minutes: i64) -> ImageFacts {
        ImageFacts {
            id: Uuid::new_v4(),
            name: name.to_owned(),
            in_project: true,
            created: chrono::DateTime::from_timestamp(minutes * 60, 0)
                .expect("a representable time"),
        }
    }

    /// The same, published to the whole silo rather than to our project.
    fn silo(name: &str, minutes: i64) -> ImageFacts {
        ImageFacts {
            in_project: false,
            ..ours(name, minutes)
        }
    }

    fn names(images: &[RecycledImage]) -> Vec<&str> {
        images.iter().map(|i| i.name.as_str()).collect()
    }

    fn kept_names(images: &[KeptImage]) -> Vec<&str> {
        images.iter().map(|i| i.name.as_str()).collect()
    }

    /// A rack's worth of images: three generations of each of our kinds,
    /// alongside the base images they were built from.
    fn a_rack() -> Vec<ImageFacts> {
        vec![
            ours("vw-vivado-20260101000000", 1),
            ours("vw-vivado-20260601000000", 2),
            ours("vw-vivado-20260806000000", 3),
            ours("vw-helios-20260101000000", 1),
            ours("vw-helios-20260806000000", 3),
            ours("vw-artifact-20260806000000", 3),
            silo("ubuntu-24-04-20260108", 0),
            silo("helios-3-base-20260509", 0),
        ]
    }

    /// The guarantee: whatever else happens, the image an environment created
    /// a moment from now would boot is still there afterwards.
    #[test]
    fn the_newest_of_each_family_is_never_deleted() {
        let images = a_rack();
        let plan = plan_recycle(&images, &BTreeMap::new());

        for family in [
            ImageFamily::Toolchain(Toolchain::default()),
            ImageFamily::Helios,
            ImageFamily::Artifact,
        ] {
            let newest = choose_image(&images, &family, None)
                .expect("this rack has one of each kind");
            assert!(
                !plan.delete.iter().any(|i| i.id == newest.id),
                "{} would have been deleted",
                newest.name,
            );
            assert!(
                plan.keep.iter().any(|i| i.id == newest.id && i.latest),
                "{} is not reported as the newest",
                newest.name,
            );
        }
    }

    /// The other guarantee, and the one an old environment depends on: age is
    /// no reason to delete an image somebody is still booting.
    #[test]
    fn an_image_an_environment_boots_is_never_deleted() {
        let images = a_rack();
        // The oldest vivado image there is, with two newer ones above it.
        let ancient = images[0].id;
        let in_use = BTreeMap::from([(
            ancient,
            vec!["rcgoodfellow/tenagra".to_owned()],
        )]);

        let plan = plan_recycle(&images, &in_use);

        assert!(!plan.delete.iter().any(|i| i.id == ancient));
        let kept = plan
            .keep
            .iter()
            .find(|i| i.id == ancient)
            .expect("the image in use is kept");
        assert!(!kept.latest, "it is not the newest — being in use is why");
        assert_eq!(kept.used_by, ["rcgoodfellow/tenagra"]);
    }

    /// Nothing outside the service's own naming is a candidate, whether or
    /// not anything is using it. The base images the rack publishes are the
    /// case that matters: deleting one costs an upload nobody planned for.
    #[test]
    fn an_image_that_is_not_ours_is_never_touched() {
        let images = a_rack();
        let plan = plan_recycle(&images, &BTreeMap::new());

        let mentioned: Vec<&str> = names(&plan.delete)
            .into_iter()
            .chain(kept_names(&plan.keep))
            .collect();
        for base in ["ubuntu-24-04-20260108", "helios-3-base-20260509"] {
            assert!(
                !mentioned.contains(&base),
                "{base} should not even be considered",
            );
        }
    }

    /// Named like ours but published to the silo: shared with everyone, and
    /// who else boots it is not a question answerable from here.
    #[test]
    fn a_silo_image_of_ours_is_never_deleted() {
        let images = vec![
            ours("vw-vivado-20260806000000", 3),
            silo("vw-vivado-20260101000000", 1),
        ];
        let plan = plan_recycle(&images, &BTreeMap::new());

        assert!(plan.delete.is_empty(), "{:?}", names(&plan.delete));
    }

    /// What the command is for.
    #[test]
    fn older_unused_images_of_ours_are_deleted() {
        let plan = plan_recycle(&a_rack(), &BTreeMap::new());

        assert_eq!(
            names(&plan.delete),
            [
                "vw-vivado-20260101000000",
                "vw-vivado-20260601000000",
                "vw-helios-20260101000000",
            ],
        );
    }

    /// A kind with a single image has that image as its newest, so a pass
    /// over a service that has only ever built once deletes nothing.
    #[test]
    fn a_kind_with_one_image_keeps_it() {
        let images = vec![ours("vw-artifact-20260806000000", 3)];
        let plan = plan_recycle(&images, &BTreeMap::new());

        assert!(plan.delete.is_empty());
        assert_eq!(kept_names(&plan.keep), ["vw-artifact-20260806000000"]);
    }

    /// Two images built in the same second — which the image names alone
    /// cannot tell apart — must still leave exactly one of them protected,
    /// and it must be the one an environment would boot.
    #[test]
    fn a_tie_on_creation_time_still_protects_what_would_boot() {
        let images = vec![
            ours("vw-helios-20260806220915", 7),
            ours("vw-helios-20260806220915", 7),
        ];
        let would_boot = choose_image(&images, &ImageFamily::Helios, None)
            .expect("one of them wins");

        let plan = plan_recycle(&images, &BTreeMap::new());

        assert_eq!(plan.delete.len(), 1, "the other one goes");
        assert!(!plan.delete.iter().any(|i| i.id == would_boot.id));
    }

    fn vivado(version: &str) -> Toolchain {
        Toolchain {
            name: ToolchainName::Vivado,
            version: version.parse().expect("a version"),
        }
    }

    /// A rack part way through a move to a new release: images of both, the
    /// new release's being the newer, and one from before names said.
    fn a_rack_moving_release() -> Vec<ImageFacts> {
        vec![
            ours("vw-vivado-20260901000000", 1),
            ours("vw-vivado-2025-1-20261201000000", 2),
            ours("vw-vivado-2026-2-20261201000000", 3),
            ours("vw-vivado-2026-2-20261224000000", 4),
        ]
    }

    /// The point of toolchains: a newer image of another release is not a
    /// newer image.
    #[test]
    fn a_release_gets_the_newest_image_of_that_release() {
        let images = a_rack_moving_release();
        for (version, expected) in [
            ("2025.1", "vw-vivado-2025-1-20261201000000"),
            ("2026.2", "vw-vivado-2026-2-20261224000000"),
        ] {
            let family = ImageFamily::Toolchain(vivado(version));
            let chosen = choose_image(&images, &family, None).unwrap();
            assert_eq!(chosen.name, expected);
        }
    }

    /// Deploying this before any new image has been built must leave the
    /// images already there usable.
    #[test]
    fn an_image_from_before_names_said_serves_the_default_release() {
        let images = vec![ours("vw-vivado-20260901000000", 1)];
        let family = ImageFamily::Toolchain(Toolchain::default());
        let chosen = choose_image(&images, &family, None).unwrap();
        assert_eq!(chosen.name, "vw-vivado-20260901000000");
    }

    #[test]
    fn a_release_with_no_image_is_refused_naming_what_there_is() {
        let family = ImageFamily::Toolchain(vivado("2027.1"));
        let refused = choose_image(&a_rack_moving_release(), &family, None)
            .unwrap_err()
            .to_string();
        assert_eq!(
            refused,
            "this service has no image for vivado 2027.1; \
             it has vivado 2025.1, vivado 2026.2",
        );
    }

    #[test]
    fn a_named_image_of_another_release_is_refused() {
        let mut images = a_rack_moving_release();
        images.push(ours("my-experiment", 5));
        let family = ImageFamily::Toolchain(vivado("2025.1"));

        assert!(matches!(
            choose_image(
                &images,
                &family,
                Some("vw-vivado-2026-2-20261224000000"),
            ),
            Err(ImageError::WrongToolchain { .. }),
        ));
        // Nothing in this one's name to contradict what was asked for.
        assert!(choose_image(&images, &family, Some("my-experiment")).is_ok());
    }

    /// A release nobody happens to be using today is still one a branch may
    /// ask for tomorrow.
    #[test]
    fn every_release_keeps_its_newest_image() {
        let plan = plan_recycle(&a_rack_moving_release(), &BTreeMap::new());

        assert_eq!(
            names(&plan.delete),
            [
                "vw-vivado-20260901000000",
                "vw-vivado-2026-2-20261201000000"
            ],
        );
        assert_eq!(
            kept_names(&plan.keep),
            [
                "vw-vivado-2025-1-20261201000000",
                "vw-vivado-2026-2-20261224000000",
            ],
        );
    }
}
