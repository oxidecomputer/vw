//! This module implements the vw service database
//!
//! The only state the vw service itself keeps track of is that of instances
//! within an environment.
//!
//! Environments live in a single redb table keyed by `"{user}/{name}"` with
//! the JSON encoding of an [`Environment`] as the value. Keying this way keeps
//! all of a user's environments contiguous in the table so listing them is a
//! prefix scan.

use std::path::Path;
use std::sync::OnceLock;

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use vw_api_types_versions::latest::{
    Environment, EnvironmentImages, OxideInstance, SshKeyPair, Toolchain,
    UserEnvironment, UserEnvironmentPathParam,
};
use vw_api_types_versions::v1;

use crate::reconciler::{InstanceKind, InstanceMap, UserInstance};

/// Environments keyed by `"{user}/{name}"`, valued by a JSON encoded
/// [`Environment`].
const ENVIRONMENTS: TableDefinition<&str, &str> =
    TableDefinition::new("environments");

/// Ssh keypairs keyed by `"{user}/{name}"`, valued by a JSON encoded
/// [`SshKeyPair`].
///
/// A separate table from the environments so a private key can never be
/// carried out by an endpoint that returns an [`Environment`].
const SSH_KEYS: TableDefinition<&str, &str> = TableDefinition::new("ssh_keys");

/// The process-wide database handle, established by [`init`] before either API
/// server starts.
static DB: OnceLock<Database> = OnceLock::new();

/// Error conditions for opening the database.
#[derive(thiserror::Error, Debug)]
pub(crate) enum InitError {
    #[error("opening database: {0}")]
    Open(#[from] redb::DatabaseError),
    #[error("beginning transaction: {0}")]
    Transaction(#[from] redb::TransactionError),
    #[error("opening environments table: {0}")]
    Table(#[from] redb::TableError),
    #[error("committing transaction: {0}")]
    Commit(#[from] redb::CommitError),
    #[error("the database has already been initialized")]
    AlreadyInitialized,
}

/// Error conditions for listing user enviornments.
#[derive(thiserror::Error, Debug)]
pub(crate) enum ListError {
    #[error("beginning read transaction: {0}")]
    Transaction(#[from] redb::TransactionError),
    #[error("opening environments table: {0}")]
    Table(#[from] redb::TableError),
    #[error("reading environments table: {0}")]
    Storage(#[from] redb::StorageError),
    #[error("decoding environment '{key}': {source}")]
    Decode {
        key: String,
        source: serde_json::Error,
    },
}

/// Error conditions for creating an environment db entry.
#[derive(thiserror::Error, Debug)]
pub(crate) enum CreateError {
    #[error("environment already exists")]
    EnvironmentAlreadyExists,
    #[error("encoding environment: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("beginning write transaction: {0}")]
    Transaction(#[from] redb::TransactionError),
    #[error("opening environments table: {0}")]
    Table(#[from] redb::TableError),
    #[error("writing environments table: {0}")]
    Storage(#[from] redb::StorageError),
    #[error("committing transaction: {0}")]
    Commit(#[from] redb::CommitError),
}

/// Error conditions for deleting an environment db entry.
#[derive(thiserror::Error, Debug)]
pub(crate) enum DeleteError {
    #[error("environment does not exist")]
    NoSuchEnvironment,
    #[error("beginning write transaction: {0}")]
    Transaction(#[from] redb::TransactionError),
    #[error("opening environments table: {0}")]
    Table(#[from] redb::TableError),
    #[error("writing environments table: {0}")]
    Storage(#[from] redb::StorageError),
    #[error("committing transaction: {0}")]
    Commit(#[from] redb::CommitError),
}

/// Error conditinos for retreiving environment status.
#[derive(thiserror::Error, Debug)]
pub(crate) enum GetError {
    #[error("environment does not exist")]
    NoSuchEnvironment,
    #[error("beginning read transaction: {0}")]
    Transaction(#[from] redb::TransactionError),
    #[error("opening environments table: {0}")]
    Table(#[from] redb::TableError),
    #[error("reading environments table: {0}")]
    Storage(#[from] redb::StorageError),
    #[error("decoding environment: {0}")]
    Decode(#[from] serde_json::Error),
}

/// Error conditinos for retreiving environment status.
#[derive(thiserror::Error, Debug)]
pub(crate) enum UpdateError {
    #[error("environment does not exist")]
    NoSuchEnvironment,
    #[error("environment has been deleted and recreated")]
    Replaced,
    #[error("encoding or decoding environment: {0}")]
    Json(#[from] serde_json::Error),
    #[error("beginning write transaction: {0}")]
    Transaction(#[from] redb::TransactionError),
    #[error("opening environments table: {0}")]
    Table(#[from] redb::TableError),
    #[error("writing environments table: {0}")]
    Storage(#[from] redb::StorageError),
    #[error("committing transaction: {0}")]
    Commit(#[from] redb::CommitError),
}

/// Open the database at `path`, creating it if it does not exist.
///
/// This must be called once, before any of the accessors below are used. The
/// environments table is created here so that readers never have to contend
/// with a missing table on a fresh database.
pub(crate) fn init(path: impl AsRef<Path>) -> Result<(), InitError> {
    let db = Database::create(path)?;
    let tx = db.begin_write()?;
    tx.open_table(ENVIRONMENTS)?;
    tx.open_table(SSH_KEYS)?;
    tx.commit()?;
    DB.set(db).map_err(|_| InitError::AlreadyInitialized)
}

/// The database handle established by [`init`].
///
/// Panics if [`init`] has not run. That is a service startup bug, not
/// something a request can provoke.
fn db() -> &'static Database {
    DB.get().expect("database has not been initialized")
}

/// The database key for an environment named `name` owned by `user`.
fn key(user: &str, name: &str) -> String {
    format!("{user}/{name}")
}

/// Read an environment's record, whichever version of this service wrote it.
///
/// Records from before environments had a toolchain say nothing about one, so
/// they are read as what they are and converted. Told apart by the field being
/// absent rather than by the current shape failing to parse: a toolchain that
/// is there and unreadable is an error, not a 2025.1 environment.
fn decode_environment(value: &str) -> Result<Environment, serde_json::Error> {
    #[derive(serde::Deserialize)]
    struct Probe {
        toolchain: Option<serde::de::IgnoredAny>,
    }

    if serde_json::from_str::<Probe>(value)?.toolchain.is_some() {
        serde_json::from_str(value)
    } else {
        serde_json::from_str::<v1::Environment>(value).map(Into::into)
    }
}

/// Every environment in the db, with the owning user.
pub(crate) fn list_all_environments() -> Result<Vec<UserEnvironment>, ListError>
{
    let tx = db().begin_read()?;
    let table = tx.open_table(ENVIRONMENTS)?;

    let mut environments = Vec::new();
    for entry in table.iter()? {
        let (key, value) = entry?;
        let key = key.value();
        // Keys are "{user}/{name}"; anything else did not come from here.
        let Some((user, _)) = key.split_once('/') else {
            continue;
        };
        environments.push(UserEnvironment {
            user: user.to_owned(),
            environment: decode_environment(value.value()).map_err(
                |source| ListError::Decode {
                    key: key.to_owned(),
                    source,
                },
            )?,
        });
    }

    Ok(environments)
}

/// Every environment decomposed into the individual instances that make it up.
///
/// This is the reconciler's target state: an environment always wants all
/// three of its instances, whether or not any of them exist yet.
pub(crate) fn list_all_environment_instances() -> Result<InstanceMap, ListError>
{
    let mut instances = InstanceMap::new();

    let tx = db().begin_read()?;
    let keys = tx.open_table(SSH_KEYS)?;

    for UserEnvironment { user, environment } in list_all_environments()? {
        // The public half is what gets attached to the instances. A missing
        // entry is not fatal here; the instance simply comes up without a key
        // and the reconciler says so.
        let db_key = key(&user, &environment.name);
        let public_key = match keys.get(db_key.as_str())? {
            Some(value) => serde_json::from_str::<SshKeyPair>(value.value())
                .map(|pair| pair.public_key)
                .map_err(|source| ListError::Decode {
                    key: db_key.clone(),
                    source,
                })
                .map(Some)?,
            None => None,
        };

        for kind in InstanceKind::ALL {
            let (recorded, image) = match kind {
                InstanceKind::Vivado => (
                    &environment.vivado_instance,
                    environment.images.as_ref().map(|i| &i.vivado),
                ),
                InstanceKind::Helios => (
                    &environment.helios_instance,
                    environment.images.as_ref().map(|i| &i.helios),
                ),
                InstanceKind::Artifact => (
                    &environment.artifact_instance,
                    environment.images.as_ref().map(|i| &i.artifact),
                ),
            };

            // Instance names are unique per user/environment/kind, so this
            // cannot collide with anything already inserted.
            instances.insert_overwrite(UserInstance {
                user: user.clone(),
                environment: environment.name.clone(),
                kind,
                image: image.cloned(),
                public_key: public_key.clone(),
                oxide_instance: recorded.clone(),
            });
        }
    }

    Ok(instances)
}

pub(crate) fn list_user_environments(
    user: impl AsRef<str>,
) -> Result<Vec<Environment>, ListError> {
    // Every one of this user's environments is keyed by this prefix, and redb
    // iterates in key order, so the user's entries are the contiguous run
    // starting at the first key greater than or equal to the prefix.
    let prefix = format!("{}/", user.as_ref());

    let tx = db().begin_read()?;
    let table = tx.open_table(ENVIRONMENTS)?;

    let mut environments = Vec::new();
    for entry in table.range(prefix.as_str()..)? {
        let (key, value) = entry?;
        let key = key.value();
        if !key.starts_with(&prefix) {
            break;
        }
        environments.push(decode_environment(value.value()).map_err(
            |source| ListError::Decode {
                key: key.to_owned(),
                source,
            },
        )?);
    }

    Ok(environments)
}

pub(crate) fn create_environment(
    env: UserEnvironmentPathParam,
    toolchain: Toolchain,
    images: Option<EnvironmentImages>,
    ssh_key: &SshKeyPair,
) -> Result<(), CreateError> {
    let key = key(&env.user, &env.name);
    let value = serde_json::to_string(&Environment {
        name: env.name,
        toolchain,
        images,
        vivado_instance: None,
        helios_instance: None,
        artifact_instance: None,
    })?;
    let ssh_key = serde_json::to_string(ssh_key)?;

    // Both in one transaction: an environment without its keypair would be
    // unreachable, and a keypair without its environment would never be
    // cleaned up.
    let tx = db().begin_write()?;
    {
        let mut environments = tx.open_table(ENVIRONMENTS)?;
        if environments.get(key.as_str())?.is_some() {
            // Dropping the transaction without committing aborts it.
            return Err(CreateError::EnvironmentAlreadyExists);
        }
        environments.insert(key.as_str(), value.as_str())?;

        let mut keys = tx.open_table(SSH_KEYS)?;
        keys.insert(key.as_str(), ssh_key.as_str())?;
    }
    tx.commit()?;

    Ok(())
}

/// The keypair that opens an environment's instances.
pub(crate) fn get_environment_keys(
    env: UserEnvironmentPathParam,
) -> Result<SshKeyPair, GetError> {
    let key = key(&env.user, &env.name);

    let tx = db().begin_read()?;
    let table = tx.open_table(SSH_KEYS)?;
    let value = table
        .get(key.as_str())?
        .ok_or(GetError::NoSuchEnvironment)?;

    Ok(serde_json::from_str(value.value())?)
}

pub(crate) fn delete_environment(
    env: UserEnvironmentPathParam,
) -> Result<(), DeleteError> {
    let key = key(&env.user, &env.name);

    let tx = db().begin_write()?;
    {
        let mut environments = tx.open_table(ENVIRONMENTS)?;
        if environments.remove(key.as_str())?.is_none() {
            return Err(DeleteError::NoSuchEnvironment);
        }
        // The keypair opens nothing once the environment is gone.
        tx.open_table(SSH_KEYS)?.remove(key.as_str())?;
    }
    tx.commit()?;

    Ok(())
}

pub(crate) fn get_environment_status(
    env: UserEnvironmentPathParam,
) -> Result<Environment, GetError> {
    let key = key(&env.user, &env.name);

    let tx = db().begin_read()?;
    let table = tx.open_table(ENVIRONMENTS)?;
    let value = table
        .get(key.as_str())?
        .ok_or(GetError::NoSuchEnvironment)?;

    Ok(decode_environment(value.value())?)
}

/// Record what the rack says about one of an environment's instances.
///
/// `public_key` is the environment's key as the caller last read it, and is
/// what says the record is still the one the caller was looking at. A name is
/// not enough: an environment can be deleted and recreated while a reconciler
/// pass is waiting on the rack, and recording the old environment's instance
/// against the new one is what would make the new one adopt it. Every
/// environment gets a keypair of its own, so the key tells them apart.
///
/// One transaction, so that nothing can be replaced between the check and the
/// write.
pub(crate) fn update_instance_status(
    env: UserEnvironmentPathParam,
    public_key: Option<&str>,
    kind: InstanceKind,
    instance: Option<OxideInstance>,
) -> Result<(), UpdateError> {
    update_instance_status_in(db(), env, public_key, kind, instance)
}

fn update_instance_status_in(
    db: &Database,
    env: UserEnvironmentPathParam,
    public_key: Option<&str>,
    kind: InstanceKind,
    instance: Option<OxideInstance>,
) -> Result<(), UpdateError> {
    let key = key(&env.user, &env.name);

    let tx = db.begin_write()?;
    {
        let mut environments = tx.open_table(ENVIRONMENTS)?;
        let mut environment = match environments.get(key.as_str())? {
            Some(value) => decode_environment(value.value())?,
            None => return Err(UpdateError::NoSuchEnvironment),
        };

        let recorded_key = match tx.open_table(SSH_KEYS)?.get(key.as_str())? {
            Some(value) => Some(
                serde_json::from_str::<SshKeyPair>(value.value())?.public_key,
            ),
            None => None,
        };
        if recorded_key.as_deref() != public_key {
            return Err(UpdateError::Replaced);
        }

        let slot = match kind {
            InstanceKind::Vivado => &mut environment.vivado_instance,
            InstanceKind::Helios => &mut environment.helios_instance,
            InstanceKind::Artifact => &mut environment.artifact_instance,
        };
        *slot = instance;

        let value = serde_json::to_string(&environment)?;
        environments.insert(key.as_str(), value.as_str())?;
    }
    tx.commit()?;

    Ok(())
}

#[cfg(test)]
mod update_test {
    use super::*;

    #[test]
    fn a_status_for_a_replaced_environment_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create(dir.path().join("vw.redb")).unwrap();
        let env = UserEnvironmentPathParam {
            user: "ferris".into(),
            name: "alpha".into(),
        };
        let record = serde_json::to_string(&Environment {
            name: "alpha".into(),
            toolchain: Toolchain::default(),
            images: None,
            vivado_instance: None,
            helios_instance: None,
            artifact_instance: None,
        })
        .unwrap();
        let keys = serde_json::to_string(&SshKeyPair {
            public_key: "new".into(),
            private_key: "private".into(),
        })
        .unwrap();
        let tx = db.begin_write().unwrap();
        tx.open_table(ENVIRONMENTS)
            .unwrap()
            .insert("ferris/alpha", record.as_str())
            .unwrap();
        tx.open_table(SSH_KEYS)
            .unwrap()
            .insert("ferris/alpha", keys.as_str())
            .unwrap();
        tx.commit().unwrap();

        let seen = OxideInstance {
            id: Some(uuid::Uuid::new_v4()),
            state: oxide::types::InstanceState::Stopping,
            external_ip: None,
            internal_ip: None,
        };
        let update = |key| {
            update_instance_status_in(
                &db,
                env.clone(),
                Some(key),
                InstanceKind::Vivado,
                Some(seen.clone()),
            )
        };
        let recorded = || {
            let tx = db.begin_read().unwrap();
            let table = tx.open_table(ENVIRONMENTS).unwrap();
            let value = table.get("ferris/alpha").unwrap().unwrap();
            decode_environment(value.value()).unwrap().vivado_instance
        };

        // From a pass that read the environment this one replaced.
        assert!(matches!(update("old"), Err(UpdateError::Replaced)));
        assert!(recorded().is_none());

        update("new").unwrap();
        assert_eq!(recorded().unwrap().id, seen.id);
    }
}

#[cfg(test)]
mod decode_test {
    use super::*;

    fn record(extra: &str, image: &str) -> String {
        let image =
            format!(r#"{{"id":"{}","name":"{image}"}}"#, uuid::Uuid::new_v4());
        format!(
            r#"{{"name":"alpha",{extra}"images":{{"vivado":{image},"helios":{image},"artifact":{image}}},
               "vivado_instance":null,"helios_instance":null,"artifact_instance":null}}"#
        )
    }

    /// The database outlives the service that wrote it, and every environment
    /// on the rack was recorded without a toolchain.
    #[test]
    fn a_record_from_before_toolchains_is_read_by_its_image() {
        for (image, expected) in [
            ("vw-vivado-20260917123456", "vivado 2025.1"),
            ("vw-vivado-2026-2-20261224204600", "vivado 2026.2"),
            ("somebodys-own", "vivado 2025.1"),
        ] {
            let read = decode_environment(&record("", image)).unwrap();
            assert_eq!(read.toolchain.to_string(), expected, "{image}");
            assert_eq!(read.images.unwrap().vivado.name, image);
        }
    }

    #[test]
    fn a_recorded_toolchain_is_what_it_says() {
        let written = r#""toolchain":{"name":"vivado","version":"2026.2"},"#;
        let read =
            decode_environment(&record(written, "somebodys-own")).unwrap();
        assert_eq!(read.toolchain.to_string(), "vivado 2026.2");
    }

    #[test]
    fn an_unreadable_toolchain_is_not_mistaken_for_an_old_record() {
        let written = r#""toolchain":{"name":"other","version":"1.0"},"#;
        assert!(decode_environment(&record(written, "x")).is_err());
    }
}
