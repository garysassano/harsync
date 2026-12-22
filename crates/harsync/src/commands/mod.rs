//! One function per subcommand.

pub mod bundle;
pub mod inspect;
pub mod mcp;
pub mod sync;

use harsync_core::{Config, Env, StateStore};

use crate::cli::Cli;

/// What nearly every command starts from.
struct Session {
    env: Env,
    cfg: Config,
    store: StateStore,
}

impl Session {
    fn load(args: &Cli) -> anyhow::Result<Self> {
        let env = Env::from_process()?;
        let path = env.config_path(args.config.as_deref());
        let (cfg, _) = Config::load_with_includes(&path, &env)?;
        let store = StateStore::new(env.state_dir());
        Ok(Self { env, cfg, store })
    }
}
