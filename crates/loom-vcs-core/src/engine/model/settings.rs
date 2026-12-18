use jj_lib::config::{ConfigLayer, ConfigSource, ConfigValue, StackedConfig};
use jj_lib::settings::UserSettings;

use crate::error::{EngineContext, Result};

/// Who authors and commits changes in a store. Comes from the person's rules for the repo, never from the environment
/// of an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub name: String,
    pub email: String,
}

/// Options that hold for every operation on an opened store.
#[derive(Clone, Debug)]
pub struct StoreOptions {
    pub identity: Identity,
    /// A fixed time for commits and operations, as RFC 3339. Tests set it so nothing reads the wall clock.
    pub fixed_time: Option<String>,
    /// A seed for change ids, so tests get the same ids on every run.
    pub id_seed: Option<u64>,
    /// When keep refs are folded into the archive chain.
    pub keep: crate::engine::store_git::KeepPolicy,
    /// Signs commits as the person. Without it nothing is signed.
    pub signer: Option<super::signing::SignFn>,
    /// Where logins for remotes on other machines are found.
    pub network: crate::network::Network,
}

pub(crate) fn user_settings(opts: &StoreOptions) -> Result<UserSettings> {
    let mut config = StackedConfig::with_defaults();
    let mut layer = ConfigLayer::empty(ConfigSource::User);
    fn set(layer: &mut ConfigLayer, key: &'static str, value: ConfigValue) -> Result<()> {
        layer.set_value(key, value).ctx(&format!("setting {key}")).map(|_| ())
    }
    set(&mut layer, "user.name", opts.identity.name.clone().into())?;
    set(&mut layer, "user.email", opts.identity.email.clone().into())?;
    // Hooks, fsmonitor commands and signing programs are never run by the engine.
    set(&mut layer, "fsmonitor.backend", "none".into())?;
    // With a signing callback, rewrites of the person's signed commits (a restacked stack) are signed again; snapshots
    // and sealing choose their own behaviour.
    let behavior = if opts.signer.is_some() { "keep" } else { "drop" };
    set(&mut layer, "signing.behavior", behavior.into())?;
    // Large new files are still saved; loom-vcs decides what is published, not the snapshot.
    set(&mut layer, "snapshot.max-new-file-size", i64::MAX.into())?;
    set(&mut layer, "snapshot.auto-track", "all()".into())?;
    if let Some(time) = &opts.fixed_time {
        set(&mut layer, "debug.commit-timestamp", time.clone().into())?;
        set(&mut layer, "debug.operation-timestamp", time.clone().into())?;
    }
    if let Some(seed) = opts.id_seed {
        set(&mut layer, "debug.randomness-seed", i64::try_from(seed).unwrap_or(i64::MAX).into())?;
    }
    set(&mut layer, "operation.hostname", "loom-vcs".into())?;
    set(&mut layer, "operation.username", opts.identity.email.clone().into())?;
    config.add_layer(layer);
    UserSettings::from_config_and_home_dir(config, None).ctx("reading engine settings")
}
