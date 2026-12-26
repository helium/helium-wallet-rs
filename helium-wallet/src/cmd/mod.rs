use crate::{
    result::{anyhow, bail, Error, Result},
    wallet::Wallet,
};
use helium_lib::{
    b64,
    blockchain_api::{
        self,
        types::{ApiTransactions, StatusResponse, TokenAmount, TransactionData},
    },
    client::{self, SolanaRpcClient},
    keypair::{to_pubkey, Keypair, Pubkey, Signature, Signer},
    priority_fee,
    programs::KnownProgram,
    solana_client::{
        self, rpc_request::RpcResponseErrorData, rpc_response::RpcSimulateTransactionResult,
    },
    solana_sdk::transaction::VersionedTransaction,
    swap::SignedSwap,
    verify::{self, swap_route::SwapRouteError},
};
use serde_json::json;
use std::{
    env, fs, io,
    ops::Deref,
    path::{Path, PathBuf},
    slice,
    str::FromStr,
    sync::{Arc, OnceLock},
    time::Duration,
};
use zeroize::Zeroizing;

pub mod assets;
pub mod balance;
pub mod burn;
pub mod completion;
pub mod create;
pub mod dc;
pub mod export;
pub mod hotspots;
pub mod info;
pub mod ledger;
pub mod memo;
pub mod price;
pub mod router;
pub mod sign;
pub mod source;
pub mod squads;
pub mod swap;
pub mod transfer;
pub mod upgrade;

pub use source::WalletSource;

/// Common options for most wallet commands
#[derive(clap::Args)]
pub struct Opts {
    /// Wallet source(s) to use. Either a path to an encrypted key file, or a
    /// Ledger device URL (`usb://ledger?key=<account>/<change>`).
    #[arg(
        short = 'f',
        long = "file",
        number_of_values(1),
        default_value = "wallet.key"
    )]
    files: Vec<WalletSource>,

    /// Solana RPC URL to use.
    #[arg(long, default_value = "m")]
    url: String,

    /// Memoized client, built once on first `client()` call. Every command's
    /// `run()` calls `opts.client()`; without this each invocation would spin
    /// up a second reqwest pool and RPC client distinct from the one used to
    /// seed the global KTA cache in `main`. `clap(skip)` keeps it out of the
    /// argument parser.
    #[arg(skip)]
    client: OnceLock<client::Client>,
}

// Manual impl: `client::Client` holds reqwest/RPC handles that don't
// implement `Debug`, and the cache state isn't useful debug output anyway.
impl std::fmt::Debug for Opts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opts")
            .field("files", &self.files)
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl Opts {
    pub fn sources(&self) -> &[WalletSource] {
        &self.files
    }

    /// Resolve the wallet's Solana public key, opening a Ledger if the source
    /// requires it. Does not prompt for a password.
    pub fn load_pubkey(&self) -> Result<Pubkey> {
        match self.files.first() {
            None => bail!("at least one wallet source expected"),
            Some(WalletSource::Ledger { path, serial, .. }) => {
                if self.files.len() > 1 {
                    bail!("a Ledger source cannot be combined with other wallets");
                }
                let kp = helium_crypto::ledger::Keypair::from_derivation_path(
                    helium_crypto::Network::MainNet,
                    path.clone(),
                    serial.as_deref(),
                )?;
                to_pubkey(&kp.public_key).map_err(Error::from)
            }
            Some(WalletSource::File(_)) => Ok(self.load_wallet()?.public_key),
        }
    }

    pub fn maybe_wallet_key(&self, wallet: Option<Pubkey>) -> Result<Pubkey> {
        match wallet {
            Some(pubkey) => Ok(pubkey),
            None => self.load_pubkey(),
        }
    }

    pub fn load_wallet(&self) -> Result<Wallet> {
        let mut files_iter = self.files.iter().map(|s| match s {
            WalletSource::File(path) => Ok(path),
            WalletSource::Ledger { .. } => Err(anyhow!(
                "this command does not yet support Ledger sources; use a key file"
            )),
        });
        let mut first_wallet = match files_iter.next() {
            Some(path) => {
                let mut reader = fs::File::open(path?)?;
                Wallet::read(&mut reader)?
            }
            None => bail!("At least one wallet file expected"),
        };

        for path in files_iter {
            let mut reader = fs::File::open(path?)?;
            let w = Wallet::read(&mut reader)?;
            first_wallet.absorb_shard(&w)?;
        }

        Ok(first_wallet)
    }

    pub fn load_keypair(&self, password: &[u8]) -> Result<Arc<Keypair>> {
        let wallet = self.load_wallet()?;
        wallet.decrypt(password)
    }

    /// Resolve the wallet to a Solana SDK signer. For File sources this
    /// prompts for a password and decrypts the keyfile; for Ledger sources
    /// it opens the device (no password). The returned signer can be passed
    /// to any helium-lib function expecting `&dyn Signer`.
    pub fn load_signer(&self) -> Result<Arc<dyn Signer + Send + Sync>> {
        match self.files.first() {
            None => bail!("at least one wallet source expected"),
            Some(WalletSource::Ledger { path, serial, .. }) => {
                if self.files.len() > 1 {
                    bail!("a Ledger source cannot be combined with other wallets");
                }
                let kp = helium_crypto::ledger::Keypair::from_derivation_path(
                    helium_crypto::Network::MainNet,
                    path.clone(),
                    serial.as_deref(),
                )?
                .with_blind_sign_hook(print_blind_sign_hash);
                Ok(Arc::new(kp))
            }
            Some(WalletSource::File(_)) => {
                let password = get_wallet_password(false)?;
                Ok(self.load_keypair(password.as_bytes())?)
            }
        }
    }

    /// Return the shared client for this invocation, building it once and
    /// caching it. Subsequent calls (and the per-command `run()` calls) hand
    /// back a clone of the same `Arc`-backed handles, so the whole process
    /// shares a single reqwest pool and RPC client — the same instance used to
    /// seed the global KTA cache.
    pub fn client(&self) -> Result<client::Client> {
        if let Some(client) = self.client.get() {
            return Ok(client.clone());
        }
        let (rpc_url, cert_url) = resolve_endpoints(self.url.as_str());
        let client = client::Client::new(&rpc_url, &cert_url)?;
        // Ignore the Err: a concurrent caller may have set it first, in which
        // case `get()` below returns that instance and ours is dropped.
        let _ = self.client.set(client);
        Ok(self
            .client
            .get()
            .expect("client set above or by a concurrent caller")
            .clone())
    }

    /// Build a blockchain-api client for this invocation's cluster.
    ///
    /// Uses `HELIUM_BLOCKCHAIN_API_URL` if set; otherwise defaults to the
    /// mainnet endpoint. Devnet has no built-in default yet, so it requires the
    /// environment variable to be set explicitly.
    pub fn blockchain_api(&self) -> Result<blockchain_api::Client> {
        if let Ok(url) = env::var(blockchain_api::API_URL_ENV) {
            return Ok(blockchain_api::Client::new(url));
        }
        if client::is_devnet(&self.url) {
            bail!(
                "no default blockchain-api URL for devnet; set {}",
                blockchain_api::API_URL_ENV
            );
        }
        // Default to the mainnet API. Warn when the RPC cluster isn't a
        // recognized mainnet alias, so a custom/other-cluster `--url` doesn't
        // silently build and submit against mainnet.
        if !matches!(self.url.as_str(), "m" | "mainnet" | "mainnet-beta") {
            eprintln!(
                "warning: {env} is unset; defaulting to the mainnet blockchain-api \
                 ({DEFAULT_BLOCKCHAIN_API_URL}) while --url is {url:?}. Set {env} if this \
                 cluster uses a different blockchain-api.",
                env = blockchain_api::API_URL_ENV,
                url = self.url,
            );
        }
        Ok(blockchain_api::Client::new(DEFAULT_BLOCKCHAIN_API_URL))
    }
}

/// Default mainnet blockchain-api base URL, used when
/// `HELIUM_BLOCKCHAIN_API_URL` is unset.
pub const DEFAULT_BLOCKCHAIN_API_URL: &str = "https://my-helium.web.helium.io/api/v1";

/// Resolve a `--url` value (a moniker or a raw URL) into concrete RPC and
/// certificate-service endpoints, honoring the `*_MAINNET_URL` / `*_DEVNET_URL`
/// environment overrides. Environment policy lives in the binary, not in
/// `helium-lib`; the library takes explicit URLs via [`client::Client::new`].
fn resolve_endpoints(url: &str) -> (String, String) {
    fn env_or(key: &str, default: &str) -> String {
        std::env::var(key).unwrap_or_else(|_| default.to_string())
    }
    let rpc_url = match url {
        "m" | "mainnet-beta" => env_or(client::SOLANA_URL_MAINNET_ENV, client::SOLANA_URL_MAINNET),
        "d" | "devnet" => env_or(client::SOLANA_URL_DEVNET_ENV, client::SOLANA_URL_DEVNET),
        url => url.to_string(),
    };
    let cert_url = match url {
        "d" | "devnet" => env_or(client::CERT_URL_DEVNET_ENV, client::CERT_URL_DEVNET),
        url if client::is_devnet(url) => {
            env_or(client::CERT_URL_DEVNET_ENV, client::CERT_URL_DEVNET)
        }
        _ => env_or(client::CERT_URL_MAINNET_ENV, client::CERT_URL_MAINNET),
    };
    (rpc_url, cert_url)
}

/// Blind-sign hook installed on every Ledger keypair we hand out. Fires
/// just before the device receives a SIGN_MESSAGE APDU that's going to
/// blind-sign (any program outside the Solana app's clear-sign whitelist).
/// Prints the SHA-256 the device will display in base58 to stderr so the
/// user can compare. helium-crypto no longer prints this itself; it's our
/// job to surface for any caller that wants the UX.
fn print_blind_sign_hash(hash: &[u8; 32]) {
    eprintln!(
        "→ Ledger blind-sign — verify hash on device: {}",
        bs58::encode(hash).into_string()
    );
}

#[derive(Debug, Clone, clap::Args)]
pub struct CommitOpts {
    /// Commit the transaction
    #[arg(long)]
    commit: bool,
    /// Seconds to wait for the submitted transaction to confirm. The wallet
    /// returns success only when the signature reaches `confirmed`
    /// commitment. Bump this if you're signing on a slow device (e.g.
    /// reading a blind-sign hash on a Ledger Flex) and the recent_blockhash
    /// might expire before submission.
    #[arg(long, default_value_t = 90)]
    confirm_timeout_secs: u64,
}

/// Map a Solana client error into our `Error`, lifting any preflight
/// simulation logs and RPC message into the error context so a failed
/// send/simulate reports *why* (program logs) rather than an opaque code.
fn context_err(client_err: solana_client::client_error::ClientError) -> Error {
    let mut captured_logs: Option<Vec<String>> = None;
    let mut error_message: Option<String> = None;
    if let solana_client::client_error::ClientErrorKind::RpcError(
        solana_client::rpc_request::RpcError::RpcResponseError {
            data:
                RpcResponseErrorData::SendTransactionPreflightFailure(RpcSimulateTransactionResult {
                    logs,
                    ..
                }),
            message,
            ..
        },
    ) = &client_err.kind
    {
        logs.clone_into(&mut captured_logs);
        error_message = Some(message.clone());
    }
    let mut mapped = Error::from(client_err);
    if let Some(message) = error_message {
        mapped = mapped.context(message);
    }
    if let Some(logs) = captured_logs.as_ref() {
        if let Ok(serialized_logs) = serde_json::to_string(logs) {
            mapped = mapped.context(serialized_logs);
        }
    }
    mapped
}

impl CommitOpts {
    /// Sign and commit transactions built by the blockchain-api.
    ///
    /// Decodes the unsigned transactions in `response`, shows them for review,
    /// signs each locally with `signer`, then:
    /// Every run simulates. Without `--commit` it stops there and broadcasts
    /// nothing; with `--commit` it signs and submits the batch via the API,
    /// polling until the batch reaches a terminal status. The flag is the only
    /// decision point, and it behaves the same piped as it does on a terminal.
    ///
    /// Signing happens only once `--commit` is given, so a Ledger is never
    /// touched for a dry run. `signing` controls how:
    /// [`ApiSigning::FreshBlockhash`] refreshes the blockhash and signs as sole
    /// signer; [`ApiSigning::PreserveCosigned`] fills only the wallet's slot,
    /// keeping the server's message/blockhash/co-signatures intact.
    ///
    /// The blockchain-api sets priority fee, compute budget, and lookup tables
    /// server-side; there are no local priority-fee knobs.
    pub async fn commit_via_api<C, R>(
        &self,
        api: &blockchain_api::Client,
        rpc: &C,
        response: &R,
        signer: &(dyn Signer + Send + Sync),
        signing: ApiSigning,
    ) -> Result<CommitResponse>
    where
        C: AsRef<SolanaRpcClient>,
        R: ApiTransactions,
    {
        let data = response.transaction_data();
        let unsigned = data.decode_transactions()?;
        let max_priority_fee = unsigned
            .iter()
            .map(|tx| verify::assert_priority_fee_within(tx, priority_fee::MAX_PRIORITY_FEE))
            .sum::<std::result::Result<u64, _>>()?;
        display_action_for_review(
            data,
            response.estimated_sol_fee(),
            &unsigned,
            max_priority_fee,
        );

        // Signing is what refuses a transaction this wallet cannot sign, and it
        // runs only under `--commit`. Asking the same question here means a dry
        // run reports that refusal instead of reporting success on a
        // transaction that fails the moment a key is asked for.
        if matches!(signing, ApiSigning::FreshBlockhash) {
            let wallet = signer.pubkey();
            unsigned
                .iter()
                .try_for_each(|tx| verify::assert_sole_signer(tx, &wallet))?;
        }

        let solana = rpc.as_ref();

        // Simulate on both paths. Without `--commit` that is the whole point of
        // the run; with it, a transaction that cannot succeed is caught before a
        // Ledger is touched.
        simulate_unsigned(solana, &unsigned).await?;

        if !self.commit {
            return Ok(CommitResponse::None);
        }

        let signed = sign_for_submit(solana, unsigned, signer, signing).await?;
        self.submit(api, solana, data, &signed).await
    }

    /// Commit a swap the library has checked (a
    /// [`helium_lib::swap::PreparedSwap`] from [`helium_lib::swap::prepare`]).
    /// `unsigned` is the checked transaction, which the checks decoded from
    /// `data` and gave a fresh blockhash, so it is not the transaction `data`
    /// carries.
    ///
    /// The unsigned transaction is shown for review either way. Without
    /// `--commit` nothing is signed or broadcast, so a Ledger is never touched
    /// for a dry run. With it, `sign` runs once and its transaction is refused
    /// unless its message equals `unsigned`'s; `data`, the envelope that was
    /// displayed, is then submitted with it via the API and confirmed as
    /// [`Self::commit_via_api`] does. That message check is what this function
    /// enforces about the signed transaction. That `sign` is
    /// [`helium_lib::swap::PreparedSwap::sign`] is a contract on the caller.
    pub async fn commit_swap_via_api<C: AsRef<SolanaRpcClient>>(
        &self,
        api: &blockchain_api::Client,
        rpc: &C,
        data: &TransactionData,
        unsigned: &VersionedTransaction,
        sign: impl FnOnce() -> std::result::Result<SignedSwap, SwapRouteError>,
    ) -> Result<CommitResponse> {
        let max_priority_fee =
            verify::assert_priority_fee_within(unsigned, priority_fee::MAX_PRIORITY_FEE)?;
        display_action_for_review(data, None, slice::from_ref(unsigned), max_priority_fee);
        if !self.commit {
            return Ok(CommitResponse::None);
        }
        let signed = sign()?;
        if signed.transaction.message != unsigned.message {
            bail!("the signed transaction is not the one reviewed");
        }
        self.submit(api, rpc.as_ref(), data, &[signed.transaction])
            .await
    }

    /// Submit signed transactions via the API, poll until the batch reaches
    /// a terminal status, and confirm the result against the wallet's RPC.
    async fn submit(
        &self,
        api: &blockchain_api::Client,
        solana: &SolanaRpcClient,
        data: &TransactionData,
        signed: &[VersionedTransaction],
    ) -> Result<CommitResponse> {
        let submitted = api.submit_signed(data, signed, true).await?;
        let timeout = Duration::from_secs(self.confirm_timeout_secs);
        let status = api
            .poll_status(
                &submitted.batch_id,
                blockchain_api::DEFAULT_POLL_INTERVAL,
                timeout,
            )
            .await?;
        let response = commit_response_from_status(status)?;
        ensure_reported_signatures(signed, &response)?;
        confirm_against_rpc(solana, &response).await?;
        Ok(response)
    }
}

/// Refuse a reported batch unless its signatures are exactly the submitted
/// transactions' own, each transaction's first signature being its id.
///
/// The status comes from the service the transactions were submitted to, so
/// a signature it reports is checked against the RPC only once it is known to
/// be one of the transactions this wallet signed.
fn ensure_reported_signatures(
    signed: &[VersionedTransaction],
    response: &CommitResponse,
) -> Result<()> {
    let mut submitted = signed
        .iter()
        .map(|tx| tx.signatures.first().copied())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| anyhow!("a submitted transaction carries no signature"))?;
    let mut reported = response.signatures();
    submitted.sort();
    reported.sort();
    if submitted != reported {
        let list = |signatures: &[Signature]| {
            signatures
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        bail!(
            "the service reported signatures {} for transactions signed as {}",
            list(&reported),
            list(&submitted)
        );
    }
    Ok(())
}

/// Confirm the batch really landed, by asking the wallet's own RPC.
///
/// Submission and polling both go through the transaction-building service, so
/// on its own a reported success is that service's claim. Re-checking the
/// signatures against `--url` turns it from an oracle into a relay.
async fn confirm_against_rpc(solana: &SolanaRpcClient, response: &CommitResponse) -> Result<()> {
    let signatures = response.signatures();
    if signatures.is_empty() {
        return Ok(());
    }
    let statuses = solana
        .get_signature_statuses(&signatures)
        .await
        .map_err(context_err)?
        .value;
    for (signature, status) in signatures.iter().zip(statuses) {
        match status {
            Some(status) if status.err.is_none() => {}
            Some(status) => bail!(
                "the service reported {signature} confirmed, but this RPC reports it failed: {:?}",
                status.err
            ),
            None => bail!(
                "the service reported {signature} confirmed, but this RPC has no record of it"
            ),
        }
    }
    Ok(())
}

/// Sign the server-built transactions for submission. Fetches a fresh blockhash
/// only here (not on the dry-run path), and only for the [`ApiSigning::FreshBlockhash`]
/// case; [`ApiSigning::PreserveCosigned`] keeps the server's message intact.
async fn sign_for_submit(
    solana: &SolanaRpcClient,
    unsigned: Vec<VersionedTransaction>,
    signer: &(dyn Signer + Send + Sync),
    signing: ApiSigning,
) -> Result<Vec<VersionedTransaction>> {
    match signing {
        ApiSigning::FreshBlockhash => {
            let (blockhash, _) = solana
                .get_latest_blockhash_with_commitment(solana.commitment())
                .await?;
            unsigned
                .into_iter()
                .map(|mut tx| {
                    tx.message.set_recent_blockhash(blockhash);
                    VersionedTransaction::try_new(tx.message, &[signer]).map_err(Error::from)
                })
                .collect()
        }
        ApiSigning::PreserveCosigned => unsigned
            .into_iter()
            .map(|tx| {
                verify::assert_not_nonce_anchored(&tx)?;
                sign_owner_in_place(tx, signer)
            })
            .collect(),
    }
}

/// Simulate each unsigned transaction (no signature check, server-replaced
/// blockhash) to surface errors before signing/submitting. Includes the program
/// logs in the error so a failing CPI is diagnosable.
async fn simulate_unsigned(
    solana: &SolanaRpcClient,
    unsigned: &[VersionedTransaction],
) -> Result<()> {
    use helium_lib::solana_client::rpc_config::RpcSimulateTransactionConfig;
    let config = RpcSimulateTransactionConfig {
        sig_verify: false,
        replace_recent_blockhash: true,
        ..Default::default()
    };
    for tx in unsigned {
        let result = solana
            .simulate_transaction_with_config(tx, config.clone())
            .await
            .map_err(context_err)?;
        if let Some(err) = result.value.err {
            let logs = result.value.logs.unwrap_or_default().join("\n");
            return Err(if logs.is_empty() {
                anyhow!("transaction simulation failed: {err}")
            } else {
                anyhow!("transaction simulation failed: {err}\n{logs}")
            });
        }
    }
    Ok(())
}

/// How [`CommitOpts::commit_via_api`] signs the transactions the blockchain-api
/// built.
#[derive(Debug, Clone, Copy)]
pub enum ApiSigning {
    /// Refresh the blockhash and sign as the sole signer. The default for the
    /// server-built, single-signer transactions the API returns.
    FreshBlockhash,
    /// Preserve the message, blockhash, and any co-signatures already present,
    /// filling in only the wallet's slot. Required for the ECC-verifier-co-signed
    /// data-only issue transaction and the rewards-oracle-co-signed claim.
    PreserveCosigned,
}

/// Fill in the wallet's signature on a server-built transaction without
/// altering the message, its blockhash, or any co-signatures already present.
/// Locates the wallet among the required signers and writes only that slot;
/// other signers' slots are left untouched.
fn sign_owner_in_place(
    mut tx: VersionedTransaction,
    signer: &(dyn Signer + Send + Sync),
) -> Result<VersionedTransaction> {
    let owner = signer.pubkey();
    let index = tx
        .message
        .static_account_keys()
        .iter()
        .position(|key| *key == owner)
        .filter(|index| *index < tx.message.header().num_required_signatures as usize)
        .ok_or_else(|| anyhow!("wallet is not a required signer of the transaction"))?;

    // A well-formed tx sizes `signatures` to `num_required_signatures`; guard
    // against a malformed server response so a short vector errors cleanly
    // instead of panicking on the index.
    if index >= tx.signatures.len() {
        bail!(
            "transaction has {} signature slot(s) but the wallet must sign at index {index}",
            tx.signatures.len(),
        );
    }

    let message_data = tx.message.serialize();
    let signature = signer
        .try_sign_message(&message_data)
        .map_err(|err| anyhow!("failed to sign transaction: {err}"))?;
    tx.signatures[index] = signature;
    Ok(tx)
}

/// Map a terminal blockchain-api batch status into a [`CommitResponse`].
/// Only a fully `Confirmed` batch is success; anything else surfaces the
/// per-transaction statuses so the failure is legible.
fn commit_response_from_status(status: StatusResponse) -> Result<CommitResponse> {
    use blockchain_api::types::BatchStatus;
    if status.status != BatchStatus::Confirmed {
        let details = status
            .transactions
            .iter()
            .map(|tx| format!("{} → {:?}", tx.signature, tx.status))
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "blockchain-api batch {} ended in status {:?} [{details}]",
            status.batch_id,
            status.status,
        );
    }
    let signatures = status
        .transactions
        .iter()
        .map(|tx| Signature::from_str(&tx.signature))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|err| anyhow!("blockchain-api returned an unparseable signature: {err}"))?;
    match signatures.as_slice() {
        [] => bail!(
            "blockchain-api confirmed batch {} but returned no signatures",
            status.batch_id
        ),
        [single] => Ok(CommitResponse::Signature(*single)),
        _ => Ok(CommitResponse::Batch { signatures }),
    }
}

/// Build the human-readable review lines for API-built transactions. Combines
/// the server's declared intent (per-transaction `description` and the
/// estimated fee) with facts derived from the decoded transaction itself (fee
/// payer and instruction count) so the signer can confirm they are authorizing
/// what they intended. Returned separately from printing so it can be tested.
fn review_lines(
    data: &TransactionData,
    fee: Option<&TokenAmount>,
    unsigned: &[VersionedTransaction],
    max_priority_fee: u64,
) -> Vec<String> {
    // The estimate is the server's own figure. The priority-fee ceiling is
    // derived from the compute-budget instructions in the transaction, so it
    // holds even when the estimate does not.
    let fee_summary = match fee {
        Some(fee) => format!("est. fee ~{} SOL", fee.ui_amount_string),
        None => "fee set server-side".to_string(),
    };
    let fee_summary = format!("{fee_summary}, priority fee at most {max_priority_fee} lamports");
    let mut lines = vec![format!(
        "{} transaction(s) built by the blockchain-api, {fee_summary}",
        unsigned.len(),
    )];
    for (i, (tx, item)) in unsigned.iter().zip(&data.transactions).enumerate() {
        let description = item
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("description"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("(no description)");
        let keys = tx.message.static_account_keys();
        let payer = keys
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "<none>".to_string());
        // The description is the server's own label; the program list is decoded
        // from the transaction itself, so an unexpected program is visible even
        // when signing blind (only `transfer` verifies content semantically).
        let mut programs: Vec<String> = Vec::new();
        for ix in tx.message.instructions() {
            let program = match keys.get(ix.program_id_index as usize) {
                Some(pubkey) => KnownProgram::from_pubkey(pubkey)
                    .map(|program| program.name().to_string())
                    .unwrap_or_else(|| pubkey.to_string()),
                None => "<via lookup table>".to_string(),
            };
            if !programs.contains(&program) {
                programs.push(program);
            }
        }
        lines.push(format!(
            "[{i}] {description} (fee payer {payer}, {} instruction(s); invokes: {})",
            tx.message.instructions().len(),
            programs.join(", "),
        ));
    }
    lines
}

/// Print the review summary to stderr before transactions are signed. For
/// Ledger sources the device additionally shows a blind-sign hash (see
/// [`print_blind_sign_hash`]).
fn display_action_for_review(
    data: &TransactionData,
    fee: Option<&TokenAmount>,
    unsigned: &[VersionedTransaction],
    max_priority_fee: u64,
) {
    for line in review_lines(data, fee, unsigned, max_priority_fee) {
        eprintln!("→ {line}");
    }
}

/// The transactions in `response`, for the [`verify`] checks to read: an
/// account loaded from a lookup table is read from the wallet's own RPC node
/// and checked like any other. They are never signed;
/// [`CommitOpts::commit_via_api`] signs the ones in `response`.
pub(crate) async fn transactions_to_check<C, R>(
    rpc: &C,
    response: &R,
) -> Result<Vec<VersionedTransaction>>
where
    C: AsRef<SolanaRpcClient>,
    R: ApiTransactions,
{
    let unsigned = response.transaction_data().decode_transactions()?;
    Ok(verify::with_loaded_accounts(rpc, &unsigned).await?)
}

#[derive(Debug, Clone)]
pub struct Transaction(helium_proto::BlockchainTxn);

impl Deref for Transaction {
    type Target = helium_proto::BlockchainTxn;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::str::FromStr for Transaction {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Ok(Self(b64::decode_message(s)?))
    }
}

fn get_wallet_password(confirm: bool) -> std::io::Result<Zeroizing<String>> {
    match env::var("HELIUM_WALLET_PASSWORD") {
        Ok(str) => Ok(Zeroizing::new(str)),
        _ => get_password("Wallet Password", confirm),
    }
}

fn get_password(prompt: &str, confirm: bool) -> std::io::Result<Zeroizing<String>> {
    use dialoguer::Password;
    let mut builder = Password::new();
    builder.with_prompt(prompt);
    if confirm {
        builder.with_confirmation("Confirm password", "Passwords do not match");
    };
    builder.interact().map(Zeroizing::new)
}

/// Open `filename` for writing, restricting access to the owner on Unix.
/// Used for outputs that may contain key material.
pub fn open_output_file(filename: &Path, create: bool) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options
        .write(true)
        .create(true)
        .create_new(create)
        .truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(filename)
}

pub fn get_file_extension(filename: &Path) -> String {
    use std::ffi::OsStr;
    filename
        .extension()
        .unwrap_or_else(|| OsStr::new(""))
        .to_str()
        .unwrap()
        .to_string()
}

pub fn print_json<T: ?Sized + serde::Serialize>(value: &T) -> Result {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

#[derive(Debug, serde::Serialize)]
pub enum CommitResponse {
    Signature(helium_lib::keypair::Signature),
    /// A multi-transaction blockchain-api batch that fully confirmed.
    Batch {
        signatures: Vec<helium_lib::keypair::Signature>,
    },
    None,
}

impl CommitResponse {
    /// Whether transactions were actually submitted on-chain (as opposed to a
    /// dry run or declined commit). True for both a single signature and a
    /// confirmed batch.
    /// The signatures this response reports, for re-checking against an RPC
    /// other than the one that produced it.
    pub fn signatures(&self) -> Vec<helium_lib::keypair::Signature> {
        match self {
            Self::Signature(signature) => vec![*signature],
            Self::Batch { signatures } => signatures.clone(),
            Self::None => Vec::new(),
        }
    }

    pub fn committed(&self) -> bool {
        matches!(self, Self::Signature(_) | Self::Batch { .. })
    }
}

impl From<helium_lib::keypair::Signature> for CommitResponse {
    fn from(value: helium_lib::keypair::Signature) -> Self {
        Self::Signature(value)
    }
}

impl TryFrom<solana_client::rpc_response::RpcSimulateTransactionResult> for CommitResponse {
    type Error = Error;
    fn try_from(
        value: solana_client::rpc_response::RpcSimulateTransactionResult,
    ) -> Result<CommitResponse> {
        if let Some(err) = value.err {
            Err(err.into())
        } else {
            Ok(Self::None)
        }
    }
}

impl ToJson for CommitResponse {
    fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Signature(signature) => json!({
                "result": "ok",
                "committed": true,
                "txid": signature.to_string(),
            }),
            Self::Batch { signatures } => json!({
                "result": "ok",
                "committed": true,
                "txids": signatures.iter().map(ToString::to_string).collect::<Vec<_>>(),
            }),
            Self::None => json!({
                "result": "ok",
                "committed": false,
            }),
        }
    }
}

impl ToJson for Result<CommitResponse> {
    fn to_json(&self) -> serde_json::Value {
        match self {
            Ok(response) => response.to_json(),
            Err(err) => json!({
                "result": "error",
                "error": err.to_string()
            }),
        }
    }
}

pub fn print_simulation_response(
    result: &solana_client::rpc_response::RpcSimulateTransactionResult,
) -> Result {
    if result.err.is_some() {
        let _ = print_json(&result);
        bail!("Transaction simulation failed");
    }
    print_json(&CommitResponse::None.to_json())
}

pub fn phrase_to_words(phrase: &str) -> Vec<&str> {
    phrase.split_whitespace().collect()
}

pub trait ToJson {
    fn to_json(&self) -> serde_json::Value;
}

#[cfg(test)]
mod tests {
    use super::*;
    use helium_lib::keypair::{Pubkey, Signature};

    #[test]
    fn commit_response_signature_serializes_with_committed_true() {
        let signature = Signature::from([7u8; 64]);
        let value = CommitResponse::Signature(signature).to_json();
        assert_eq!(value["result"], json!("ok"));
        assert_eq!(value["committed"], json!(true));
        assert_eq!(value["txid"], json!(signature.to_string()));
    }

    #[test]
    fn commit_response_none_serializes_with_committed_false() {
        let value = CommitResponse::None.to_json();
        assert_eq!(value["result"], json!("ok"));
        assert_eq!(value["committed"], json!(false));
        assert!(value.get("txid").is_none());
    }

    #[test]
    fn commit_response_error_keeps_existing_shape() {
        let err: Result<CommitResponse> = Err(anyhow!("boom"));
        let value = err.to_json();
        assert_eq!(value["result"], json!("error"));
        assert!(value.get("committed").is_none());
    }

    #[test]
    fn commit_response_batch_serializes_txids() {
        let signatures = vec![Signature::from([1u8; 64]), Signature::from([2u8; 64])];
        let value = CommitResponse::Batch {
            signatures: signatures.clone(),
        }
        .to_json();
        assert_eq!(value["result"], json!("ok"));
        assert_eq!(value["committed"], json!(true));
        assert_eq!(
            value["txids"],
            json!(signatures
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>())
        );
    }

    fn status_with(
        status: helium_lib::blockchain_api::types::BatchStatus,
        signatures: &[Signature],
    ) -> StatusResponse {
        use helium_lib::blockchain_api::types::TransactionStatus;
        StatusResponse {
            batch_id: "batch".to_string(),
            status,
            submission_type: "single".to_string(),
            parallel: false,
            transactions: signatures
                .iter()
                .map(|sig| TransactionStatus {
                    signature: sig.to_string(),
                    status,
                })
                .collect(),
            jito_bundle_id: None,
        }
    }

    #[test]
    fn commit_from_status_confirmed_single_is_signature() {
        use helium_lib::blockchain_api::types::BatchStatus;
        let sig = Signature::from([3u8; 64]);
        let response = commit_response_from_status(status_with(BatchStatus::Confirmed, &[sig]))
            .expect("confirmed single maps to a signature");
        match response {
            CommitResponse::Signature(got) => assert_eq!(got, sig),
            other => panic!("expected Signature, got {other:?}"),
        }
    }

    #[test]
    fn commit_from_status_confirmed_multi_is_batch() {
        use helium_lib::blockchain_api::types::BatchStatus;
        let sigs = [Signature::from([4u8; 64]), Signature::from([5u8; 64])];
        let response = commit_response_from_status(status_with(BatchStatus::Confirmed, &sigs))
            .expect("confirmed multi maps to a batch");
        match response {
            CommitResponse::Batch { signatures } => assert_eq!(signatures, sigs.to_vec()),
            other => panic!("expected Batch, got {other:?}"),
        }
    }

    #[test]
    fn commit_from_status_non_confirmed_errors() {
        use helium_lib::blockchain_api::types::BatchStatus;
        let sig = Signature::from([6u8; 64]);
        assert!(commit_response_from_status(status_with(BatchStatus::Failed, &[sig])).is_err());
    }

    #[test]
    fn review_lines_include_intent_fee_and_payer() {
        use helium_lib::{
            blockchain_api::types::{
                ActionResponse, TokenAmount, TransactionData, TransactionItem,
            },
            solana_sdk::{
                hash::Hash,
                message::{Message, MessageHeader, VersionedMessage},
            },
        };

        let payer = Pubkey::new_unique();
        let tx = VersionedTransaction {
            signatures: vec![],
            message: VersionedMessage::Legacy(Message {
                header: MessageHeader {
                    num_required_signatures: 0,
                    num_readonly_signed_accounts: 0,
                    num_readonly_unsigned_accounts: 0,
                },
                account_keys: vec![payer],
                recent_blockhash: Hash::default(),
                instructions: vec![],
            }),
        };
        let response = ActionResponse {
            transaction_data: TransactionData {
                transactions: vec![TransactionItem {
                    serialized_transaction: "unused".to_string(),
                    metadata: Some(
                        json!({ "type": "token_transfer", "description": "Transfer HNT" }),
                    ),
                }],
                parallel: false,
                tag: None,
                action_metadata: None,
            },
            estimated_sol_fee: TokenAmount {
                amount: "895934".to_string(),
                decimals: 9,
                ui_amount: Some(0.000895934),
                ui_amount_string: "0.000895934".to_string(),
                mint: "So11111111111111111111111111111111111111112".to_string(),
            },
        };

        let lines = review_lines(
            &response.transaction_data,
            Some(&response.estimated_sol_fee),
            &[tx],
            0,
        );
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("est. fee ~0.000895934 SOL"));
        assert!(lines[0].contains("priority fee at most 0 lamports"));
        assert!(lines[1].contains("Transfer HNT"));
        assert!(lines[1].contains(&payer.to_string()));
    }

    #[test]
    fn commit_response_reports_its_signatures() {
        let sig = Signature::from([3u8; 64]);
        assert_eq!(CommitResponse::Signature(sig).signatures(), vec![sig]);
        assert_eq!(
            CommitResponse::Batch {
                signatures: vec![sig, sig]
            }
            .signatures(),
            vec![sig, sig]
        );
        assert!(CommitResponse::None.signatures().is_empty());
    }

    fn signed_with(signature: Signature) -> VersionedTransaction {
        VersionedTransaction {
            signatures: vec![signature],
            message: helium_lib::solana_sdk::message::VersionedMessage::Legacy(Default::default()),
        }
    }

    #[test]
    fn reported_signatures_must_be_the_submitted_ones() {
        let (a, b) = (Signature::from([1u8; 64]), Signature::from([2u8; 64]));
        let signed = [signed_with(a), signed_with(b)];
        ensure_reported_signatures(
            &signed,
            &CommitResponse::Batch {
                signatures: vec![b, a],
            },
        )
        .expect("the same signatures in another order");
        let other = Signature::from([9u8; 64]);
        for reported in [
            CommitResponse::Batch {
                signatures: vec![a, other],
            },
            CommitResponse::Signature(a),
            CommitResponse::Batch {
                signatures: vec![a, b, b],
            },
        ] {
            let err = ensure_reported_signatures(&signed, &reported)
                .expect_err("reported signatures that differ from the signed ones");
            assert!(
                err.to_string()
                    .starts_with("the service reported signatures"),
                "{reported:?}: {err}"
            );
        }
        ensure_reported_signatures(&signed[..1], &CommitResponse::Signature(a))
            .expect("one transaction, its own signature");
        let unsigned = [VersionedTransaction {
            signatures: vec![],
            ..signed_with(a)
        }];
        let err = ensure_reported_signatures(&unsigned, &CommitResponse::None)
            .expect_err("a transaction with no signature");
        assert_eq!(
            err.to_string(),
            "a submitted transaction carries no signature"
        );
    }

    /// Commit options, a client pair nothing listens behind, and an unsigned
    /// transaction with no priority fee, for driving `commit_swap_via_api`
    /// up to the point it would submit.
    fn swap_commit_fixture(
        commit: bool,
    ) -> (
        CommitOpts,
        blockchain_api::Client,
        Arc<SolanaRpcClient>,
        TransactionData,
        VersionedTransaction,
    ) {
        use helium_lib::solana_sdk::message::{Message, VersionedMessage};
        let payer = Pubkey::new_unique();
        let message = VersionedMessage::Legacy(Message::new(&[], Some(&payer)));
        (
            CommitOpts {
                commit,
                confirm_timeout_secs: 1,
            },
            blockchain_api::Client::new("http://127.0.0.1:1"),
            Arc::new(SolanaRpcClient::new("http://127.0.0.1:1".to_string())),
            TransactionData {
                transactions: Vec::new(),
                parallel: false,
                tag: None,
                action_metadata: None,
            },
            VersionedTransaction {
                signatures: vec![Signature::default()],
                message,
            },
        )
    }

    #[tokio::test]
    async fn a_swap_dry_run_returns_before_signing() {
        let (opts, api, rpc, data, unsigned) = swap_commit_fixture(false);
        let response = opts
            .commit_swap_via_api(&api, &rpc, &data, &unsigned, || {
                panic!("a dry run reached the signer")
            })
            .await
            .expect("dry run");
        assert!(matches!(response, CommitResponse::None));
    }

    fn signed_swap(
        data: &TransactionData,
        message: helium_lib::solana_sdk::message::VersionedMessage,
    ) -> SignedSwap {
        SignedSwap {
            quote: helium_lib::blockchain_api::types::SwapQuote {
                input_mint: String::new(),
                in_amount: String::new(),
                output_mint: String::new(),
                out_amount: String::new(),
                other_amount_threshold: String::new(),
                swap_mode: String::new(),
                slippage_bps: 0,
                price_impact_pct: String::new(),
                extra: serde_json::Value::Null,
            },
            data: data.clone(),
            transaction: VersionedTransaction {
                signatures: vec![Signature::from([1u8; 64])],
                message,
            },
            last_valid_block_height: 0,
        }
    }

    #[tokio::test]
    async fn a_signed_swap_that_is_not_the_reviewed_one_is_refused_before_submission() {
        use helium_lib::solana_sdk::message::{Message, VersionedMessage};
        let (opts, api, rpc, data, unsigned) = swap_commit_fixture(true);
        let other = VersionedMessage::Legacy(Message::new(&[], Some(&Pubkey::new_unique())));
        assert_ne!(other, unsigned.message);
        let err = opts
            .commit_swap_via_api(&api, &rpc, &data, &unsigned, || {
                Ok(signed_swap(&data, other))
            })
            .await
            .expect_err("a different message");
        // Submission would fail on the unreachable API with another error.
        assert_eq!(
            err.to_string(),
            "the signed transaction is not the one reviewed"
        );
    }

    #[tokio::test]
    async fn a_signed_swap_matching_the_reviewed_one_gets_past_the_check() {
        // Submitting needs the network, which nothing serves here, so the
        // run stops at submission with an error other than the refusal.
        let (opts, api, rpc, data, unsigned) = swap_commit_fixture(true);
        let err = opts
            .commit_swap_via_api(&api, &rpc, &data, &unsigned, || {
                Ok(signed_swap(&data, unsigned.message.clone()))
            })
            .await
            .expect_err("nothing listens, so submission fails");
        assert_ne!(
            err.to_string(),
            "the signed transaction is not the one reviewed"
        );
    }

    #[tokio::test]
    async fn a_swap_over_the_priority_fee_cap_is_refused_before_signing() {
        use helium_lib::{
            solana_sdk::{
                compute_budget::ComputeBudgetInstruction,
                message::{Message, VersionedMessage},
            },
            verify::{EnvelopeError, VerifyError},
        };
        let (opts, api, rpc, data, _) = swap_commit_fixture(true);
        // About a whole SOL in priority fee, far past the cap.
        let instructions = [
            ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
            ComputeBudgetInstruction::set_compute_unit_price(714_285_714),
        ];
        let unsigned = VersionedTransaction {
            signatures: vec![Signature::default()],
            message: VersionedMessage::Legacy(Message::new(
                &instructions,
                Some(&Pubkey::new_unique()),
            )),
        };
        let err = opts
            .commit_swap_via_api(&api, &rpc, &data, &unsigned, || {
                panic!("an over-cap fee reached the signer")
            })
            .await
            .expect_err("the fee is over the cap");
        assert!(
            matches!(
                err.downcast_ref::<VerifyError>(),
                Some(VerifyError::Envelope(EnvelopeError::PriorityFee { .. }))
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_committed_swap_calls_the_signer_and_returns_its_refusal() {
        let (opts, api, rpc, data, unsigned) = swap_commit_fixture(true);
        let taker = Pubkey::new_unique();
        let signer = Pubkey::new_unique();
        let calls = std::cell::Cell::new(0);
        // The closure refuses as `PreparedSwap::sign` refuses a wrong key, so
        // the run stops before anything is submitted.
        let err = opts
            .commit_swap_via_api(&api, &rpc, &data, &unsigned, || {
                calls.set(calls.get() + 1);
                Err(SwapRouteError::SignerNotTaker { signer, taker })
            })
            .await
            .expect_err("the signing refusal is returned");
        assert_eq!(calls.get(), 1);
        assert!(
            matches!(
                err.downcast_ref::<SwapRouteError>(),
                Some(SwapRouteError::SignerNotTaker { .. })
            ),
            "{err:?}"
        );
    }
}

/// Commands that decode what the service built and hold it to what was asked
/// for, before `commit_via_api` signs anything.
///
/// Each guard has its own tests. Its call site does not: it sits in a `run`
/// reached only through a live API and RPC, so nothing here exercises it and a
/// guard that stopped being called would keep a green suite. These pin the call
/// instead, which is weaker than running it -- it cannot see a guard called
/// with the wrong arguments -- and is what separates a guard that is wired up
/// from one that is merely defined.
#[cfg(test)]
mod guard_call_sites {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    /// The command's own code: line comments removed, so a guard named in
    /// prose does not read as a guard that is called (`:` before `//` keeps a
    /// URL intact), and everything from the test module onward dropped, so a
    /// guard exercised only by its tests does not read as one that is wired
    /// into the command.
    fn strip_comments(source: &str) -> String {
        let source = match source.find("#[cfg(test)]") {
            Some(at) => &source[..at],
            None => source,
        };
        source
            .lines()
            .map(|line| match line.find("//") {
                Some(0) => "",
                Some(at) if !line[..at].ends_with(':') => &line[..at],
                _ => line,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Where `code` calls `guard`.
    ///
    /// The guard's own `fn` definition sits above its call in every one of
    /// these files, so a match that is a definition is not a call; counting it
    /// would let the call be deleted while these still passed.
    fn call_sites(code: &str, guard: &str) -> Vec<usize> {
        code.match_indices(&format!("{guard}("))
            .filter(|(at, _)| !code[..*at].trim_end().ends_with("fn"))
            .map(|(at, _)| at)
            .collect()
    }

    /// Assert `source` calls `guard` before its first `commit_via_api`.
    fn assert_guarded(source: &str, guard: &str) {
        assert_guarded_before(source, guard, 1);
    }

    /// Assert `source` calls `guard` before its `nth` (1-based)
    /// `commit_via_api`.
    ///
    /// A command that commits twice signs two different transactions, and a
    /// guard for the second necessarily sits after the first commit. Checking
    /// every guard against the first commit would read that as unguarded.
    fn assert_guarded_before(source: &str, guard: &str, nth: usize) {
        let code = strip_comments(source);
        let commit = code
            .match_indices(".commit_via_api(")
            .nth(nth - 1)
            .unwrap_or_else(|| panic!("the command has no commit number {nth}"))
            .0;
        assert!(
            call_sites(&code, guard).iter().any(|at| *at < commit),
            "{guard} is not called before transaction {nth} is signed"
        );
    }

    #[test]
    fn a_definition_is_not_counted_as_a_call() {
        // The filter above is what makes a deleted call visible, and it is
        // load-bearing only in the case these tests never see: a file whose
        // guard is defined and never called.
        let defined_only = "fn assert_thing(a: u8) {}\n";
        assert!(call_sites(defined_only, "assert_thing").is_empty());
        assert_eq!(
            call_sites(
                "fn assert_thing(a: u8) {}\nassert_thing(1);\n",
                "assert_thing"
            )
            .len(),
            1
        );
    }

    /// Every Rust source file under `dir`.
    fn sources_under(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .expect("a source directory")
            .map(|entry| entry.expect("a directory entry").path())
            .flat_map(|path| match path.is_dir() {
                true => sources_under(&path),
                false => vec![path],
            })
            .filter(|path| path.extension().is_some_and(|extension| extension == "rs"))
            .collect()
    }

    #[test]
    fn commands_that_verify_a_response_read_it_with_its_loaded_accounts() {
        // A command that decodes the response itself refuses an honest
        // transaction whose checked account comes from a lookup table. This
        // file is where `transactions_to_check` decodes it for the others.
        let commands = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cmd");
        let verifying: Vec<_> = sources_under(&commands)
            .into_iter()
            .filter(|path| *path != commands.join("mod.rs"))
            .map(|path| {
                let source = fs::read_to_string(&path).expect("a source file");
                (path, strip_comments(&source))
            })
            .filter(|(_, code)| code.contains(".commit_via_api(") && code.contains("verify::"))
            .collect();
        assert!(!verifying.is_empty(), "no command verifies a response");
        for (path, code) in verifying {
            let name = path.display();
            assert!(
                !code.contains("decode_transactions") && !code.contains("sole_signable"),
                "{name} decodes the response itself"
            );
            assert!(
                !call_sites(&code, "transactions_to_check").is_empty(),
                "{name} does not read the transactions to check"
            );
        }
    }

    #[test]
    fn an_asset_transfer_checks_where_the_asset_goes() {
        assert_guarded(
            include_str!("assets/transfer.rs"),
            "verify::assert_asset_transfer",
        );
    }

    #[test]
    fn an_asset_transfer_proposal_checks_it_moves_nothing_itself() {
        assert_guarded(
            include_str!("assets/transfer.rs"),
            "verify::wrapped::asset_transfer",
        );
    }

    #[test]
    fn a_claim_keeps_the_rewards_oracle_signature() {
        // The oracle signs the message the server built, so signing it as the
        // sole signer, over a fresh blockhash, refuses every claim.
        let code = strip_comments(include_str!("assets/claim/one.rs"));
        assert!(code.contains("ApiSigning::PreserveCosigned"));
        assert!(!code.contains("ApiSigning::FreshBlockhash"));
    }

    #[test]
    fn a_data_credits_mint_checks_who_is_credited() {
        assert_guarded(include_str!("dc/mint.rs"), "verify::assert_dc_mint");
    }

    #[test]
    fn both_rewards_destination_paths_check_the_destination() {
        // Init and update call the same endpoint with the same standing
        // redirect to set, so leaving either unchecked leaves the redirect
        // unchecked.
        let source = strip_comments(include_str!("assets/rewards.rs"));
        assert_eq!(
            call_sites(&source, "verify::assert_rewards_destination").len(),
            2,
            "expected the init and update paths to both check"
        );
    }

    #[test]
    fn a_submission_checks_the_reported_signatures_before_the_rpc() {
        let code = strip_comments(include_str!("mod.rs"));
        let checked = call_sites(&code, "ensure_reported_signatures");
        let confirmed = call_sites(&code, "confirm_against_rpc");
        assert_eq!(confirmed.len(), 1, "one confirmation, in submit");
        assert!(
            checked.iter().any(|at| *at < confirmed[0]),
            "the reported signatures are not checked before they are confirmed"
        );
    }

    #[test]
    fn a_dc_burn_checks_its_amount_and_holder() {
        assert_guarded(include_str!("dc/burn.rs"), "verify::assert_dc_burn");
        assert_guarded(include_str!("dc/burn.rs"), "verify::wrapped::dc_burn");
    }

    #[test]
    fn a_token_burn_checks_its_amount_and_source() {
        assert_guarded(include_str!("burn.rs"), "verify::assert_spl_burn");
        assert_guarded(include_str!("burn.rs"), "assert_wraps_no_burn");
    }

    #[test]
    fn an_asset_burn_checks_it_destroys_one_owned_asset() {
        assert_guarded(include_str!("assets/burn.rs"), "verify::assert_asset_burn");
        assert_guarded(
            include_str!("assets/burn.rs"),
            "verify::wrapped::asset_burn",
        );
    }

    #[test]
    fn a_hotspot_update_checks_its_owner_and_location() {
        assert_guarded(
            include_str!("hotspots/update.rs"),
            "verify::assert_hotspot_update",
        );
    }

    #[test]
    fn adding_a_hotspot_checks_who_it_is_issued_and_onboarded_to() {
        // Two commits: the issue, then the onboard. Each guard is checked
        // against the transaction it actually guards.
        assert_guarded_before(
            include_str!("hotspots/add.rs"),
            "verify::assert_hotspot_issue",
            1,
        );
        assert_guarded_before(
            include_str!("hotspots/add.rs"),
            "verify::assert_hotspot_onboard",
            2,
        );
    }

    #[test]
    fn a_dc_delegation_checks_its_router_subdao_and_amount() {
        assert_guarded(include_str!("dc/delegate.rs"), "verify::assert_dc_delegate");
        assert_guarded(
            include_str!("dc/delegate.rs"),
            "verify::wrapped::dc_delegate",
        );
    }

    #[test]
    fn every_command_checks_the_signer_set_before_the_dry_run_returns() {
        // Placed after the early return it would only run under `--commit`,
        // where signing already refuses the same transactions -- so the dry
        // run would keep reporting success on one it cannot sign.
        let code = strip_comments(include_str!("mod.rs"));
        let checked = code
            .find("verify::assert_sole_signer")
            .expect("commit_via_api checks the signer set");
        let returns = code
            .find("if !self.commit")
            .expect("commit_via_api returns early without --commit");
        assert!(
            checked < returns,
            "the signer set is checked only after the dry run has already returned"
        );
    }

    #[test]
    fn a_swap_is_signed_only_by_the_library_swap() {
        // `commit_via_api` signs whatever it is handed, so a swap reaching it
        // would be signed past the library's checks. The one signing call is
        // the closure `commit_swap_via_api` runs only under `--commit`;
        // `a_swap_dry_run_returns_before_signing` pins that it does not run
        // otherwise.
        let code = strip_comments(include_str!("swap.rs"));
        assert!(
            !call_sites(&code, "swap::prepare").is_empty(),
            "the swap is not checked by helium_lib::swap::prepare"
        );
        assert!(
            !code.contains(".commit_via_api("),
            "the swap is re-signed by commit_via_api"
        );
        assert!(
            code.contains(".commit_swap_via_api("),
            "the swap is not committed through commit_swap_via_api"
        );
        assert_eq!(
            code.matches(".sign(").count(),
            1,
            "the swap is signed other than once"
        );
        for call in [
            "try_new(",
            "mk_transaction",
            "mk_signed_transaction",
            "try_sign",
            "sign_message",
        ] {
            assert!(
                !code.contains(call),
                "the swap reaches a signing call other than PreparedSwap::sign: {call}"
            );
        }
        assert!(
            code.contains("|| prepared.sign("),
            "the swap is signed outside commit_swap_via_api's closure"
        );
    }

    #[test]
    fn a_token_transfer_checks_its_recipients_and_amounts() {
        assert_guarded(include_str!("transfer.rs"), "assert_transfers");
    }
}
