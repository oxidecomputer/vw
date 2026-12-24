//! Version `TOOLCHAINS` of the vw APIs.
//!
//! An environment used to get the newest vivado image there was, which only
//! works while everybody wants the same release. Workspaces — and branches of
//! one workspace — move to a new release at different times, so an
//! environment is now created for a particular [`Toolchain`] and says which
//! one it has.

use iddqd::{bi_upcast, BiHashItem};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use vw_toolchain::Toolchain;

use crate::v1::{self, EnvironmentImages, OxideInstance};

/// An environment is a collection of instances that work together
/// to build, analyze and test vw designs.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Environment {
    /// The name of this environment.
    pub name: String,
    /// The toolchain this environment builds with, chosen when it was created
    /// and fixed for its life.
    pub toolchain: Toolchain,
    /// The images this environment's instances boot from, chosen when the
    /// environment was created.
    ///
    /// Absent when the service has no Oxide backend configured, in which case
    /// the environment is a bare record that will never be provisioned.
    pub images: Option<EnvironmentImages>,
    /// The Oxide instance id for the vivado instance.
    pub vivado_instance: Option<OxideInstance>,
    /// The Oxide instance id for the helios instance.
    pub helios_instance: Option<OxideInstance>,
    /// The Oxide instance id for the artifact instance.
    pub artifact_instance: Option<OxideInstance>,
}

impl From<v1::Environment> for Environment {
    /// An environment from before toolchains were recorded. The image it was
    /// pinned to is what says which one it has.
    fn from(old: v1::Environment) -> Self {
        let toolchain = old
            .images
            .as_ref()
            .and_then(|images| Toolchain::of_image(&images.vivado.name))
            .unwrap_or_default();
        Environment {
            name: old.name,
            toolchain,
            images: old.images,
            vivado_instance: old.vivado_instance,
            helios_instance: old.helios_instance,
            artifact_instance: old.artifact_instance,
        }
    }
}

impl From<Environment> for v1::Environment {
    fn from(new: Environment) -> Self {
        v1::Environment {
            name: new.name,
            images: new.images,
            vivado_instance: new.vivado_instance,
            helios_instance: new.helios_instance,
            artifact_instance: new.artifact_instance,
        }
    }
}

/// Body of a request to create an environment.
///
/// Every field is optional; an image left unset is resolved to the newest
/// image the service can see for that instance kind — for the vivado
/// instance, the newest that carries the toolchain asked for. An image named
/// here must already exist, or the request is rejected.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct EnvironmentCreate {
    /// The toolchain the environment is for.
    ///
    /// Left unset it is whatever `vivado_image` carries, when that is named,
    /// and otherwise vivado 2025.1: the release everything was on before
    /// there was a choice. Never "the newest", which would move every client
    /// that does not say as soon as a new release was published.
    #[serde(default)]
    pub toolchain: Option<Toolchain>,
    /// Name of the image the vivado instance should boot from.
    #[serde(default)]
    pub vivado_image: Option<String>,
    /// Name of the image the helios instance should boot from.
    #[serde(default)]
    pub helios_image: Option<String>,
    /// Name of the image the artifact instance should boot from.
    #[serde(default)]
    pub artifact_image: Option<String>,
}

impl From<v1::EnvironmentCreate> for EnvironmentCreate {
    fn from(old: v1::EnvironmentCreate) -> Self {
        EnvironmentCreate {
            toolchain: None,
            vivado_image: old.vivado_image,
            helios_image: old.helios_image,
            artifact_image: old.artifact_image,
        }
    }
}

/// An environment together with the owner's username.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct UserEnvironment {
    /// User the environment belongs to
    pub user: String,
    /// Environment info
    pub environment: Environment,
}

impl From<UserEnvironment> for v1::UserEnvironment {
    fn from(new: UserEnvironment) -> Self {
        v1::UserEnvironment {
            user: new.user,
            environment: new.environment.into(),
        }
    }
}

impl BiHashItem for UserEnvironment {
    type K1<'a> = &'a str;
    type K2<'a> = &'a str;

    fn key1(&self) -> Self::K1<'_> {
        self.user.as_str()
    }

    fn key2(&self) -> Self::K2<'_> {
        self.environment.name.as_str()
    }

    bi_upcast!();
}
