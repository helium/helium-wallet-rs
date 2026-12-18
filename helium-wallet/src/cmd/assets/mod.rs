use crate::cmd::*;
use helium_lib::{
    entity_key::{self, EncodedEntityKey},
    keypair::Pubkey,
    kta,
};

pub mod burn;
pub mod claim;
pub mod info;
pub mod rewards;
pub mod transfer;

/// The asset a request naming `entity_key` acts on, resolved the way the
/// blockchain-api reads the key rather than by the `--encoding` the user gave.
async fn requested_asset(entity_key: &EncodedEntityKey) -> Result<Pubkey> {
    let key = entity_key::from_api_str(&entity_key.entity_key);
    Ok(kta::for_entity_key(&key).await?.asset)
}

#[derive(Debug, clap::Args)]
pub struct Cmd {
    #[command(subcommand)]
    cmd: AssetCommand,
}

impl Cmd {
    pub async fn run(&self, opts: Opts) -> Result {
        self.cmd.run(opts).await
    }
}

#[derive(Debug, Clone, clap::Subcommand)]
/// Commands on assets
pub enum AssetCommand {
    Rewards(rewards::Cmd),
    Info(info::Cmd),
    Burn(burn::Cmd),
    Transfer(transfer::Cmd),
}

impl AssetCommand {
    pub async fn run(&self, opts: Opts) -> Result {
        match self {
            Self::Rewards(cmd) => cmd.run(opts).await,
            Self::Info(cmd) => cmd.run(opts).await,
            Self::Burn(cmd) => cmd.run(opts).await,
            Self::Transfer(cmd) => cmd.run(opts).await,
        }
    }
}
