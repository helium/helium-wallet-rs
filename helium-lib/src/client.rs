use crate::{
    anchor_lang::AccountDeserialize,
    asset,
    error::{DecodeError, Error},
    is_zero,
    keypair::{self, Pubkey},
    solana_client,
};
use futures::{stream, StreamExt, TryStreamExt};
use itertools::Itertools;
use jsonrpc_client::{JsonRpcError, SendRequest};
use std::{collections::HashMap, marker::Send, sync::Arc};
use tracing::instrument;

/// Mainnet onboarding server base URL.
pub static ONBOARDING_URL_MAINNET: &str = "https://onboarding.dewi.org/api/v3";
/// Devnet onboarding server base URL.
pub static ONBOARDING_URL_DEVNET: &str = "https://onboarding.web.test-helium.com/api/v3";

/// Mainnet ECC verifier URL.
pub static VERIFIER_URL_MAINNET: &str = "https://ecc-verifier.web.helium.io";
/// Devnet ECC verifier URL.
pub static VERIFIER_URL_DEVNET: &str = "https://ecc-verifier.web.test-helium.com";

/// Default mainnet Solana RPC endpoint.
pub static SOLANA_URL_MAINNET: &str = "https://solana-rpc.web.helium.io:443";
/// Default devnet Solana RPC endpoint.
pub static SOLANA_URL_DEVNET: &str = "https://solana-rpc.web.test-helium.com";
/// Environment variable to override the mainnet Solana RPC URL.
pub static SOLANA_URL_MAINNET_ENV: &str = "SOLANA_MAINNET_URL";
/// Environment variable to override the devnet Solana RPC URL.
pub static SOLANA_URL_DEVNET_ENV: &str = "SOLANA_DEVNET_URL";

/// Default mainnet certificate service URL.
pub static CERT_URL_MAINNET: &str = "https://api.prod.ims.nova.xyz/api/wifi/brownfield/inventory";
/// Default devnet certificate service URL.
pub static CERT_URL_DEVNET: &str = "https://api.svt.ims.nova.xyz/api/wifi/brownfield/inventory";
/// Environment variable to override the mainnet certificate URL.
pub static CERT_URL_MAINNET_ENV: &str = "CERT_MAINNET_URL";
/// Environment variable to override the devnet certificate URL.
pub static CERT_URL_DEVNET_ENV: &str = "CERT_DEVNET_URL";

/// `getMultipleAccounts` answers at most this many keys per call.
pub(crate) const MAX_ACCOUNTS_PER_REQUEST: usize = 100;

pub use crate::hotspot::cert::Client as CertClient;
pub use solana_client::nonblocking::rpc_client::RpcClient as SolanaRpcClient;

/// Returns `true` if the given URL refers to a devnet endpoint.
pub fn is_devnet(url: &str) -> bool {
    url == "d" || url.starts_with("devnet") || url.contains("test-helium")
}

/// Main Solana RPC client for helium-lib operations.
///
/// Wraps a Solana RPC client, a DAS (Digital Asset Standard) client, and a
/// certificate service client behind shared handles.
#[derive(Clone)]
pub struct Client {
    /// Solana JSON-RPC client.
    pub solana_client: Arc<SolanaRpcClient>,
    /// Digital Asset Standard API client for compressed NFT lookups.
    pub das_client: Arc<DasClient>,
    /// Certificate service client for hotspot location verification.
    pub cert_client: Arc<CertClient>,
}

/// Deserializes on-chain accounts into Anchor program types.
// `async_trait` marks each method `#[must_use]` on a return type that is already must-use.
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait GetAnchorAccount {
    /// Fetch and deserialize a single account.
    async fn anchor_account<T: AccountDeserialize>(&self, pubkey: &Pubkey) -> Result<T, Error>;
    /// Fetch and deserialize multiple accounts, returning `None` for missing ones.
    async fn anchor_accounts<T: AccountDeserialize + Send>(
        &self,
        pubkeys: &[Pubkey],
    ) -> Result<Vec<Option<T>>, Error>;
}

#[async_trait::async_trait]
impl GetAnchorAccount for SolanaRpcClient {
    async fn anchor_account<T: AccountDeserialize>(&self, pubkey: &Pubkey) -> Result<T, Error> {
        let account = self.get_account(pubkey).await?;
        let decoded = T::try_deserialize(&mut account.data.as_ref())?;
        Ok(decoded)
    }

    async fn anchor_accounts<T: AccountDeserialize + Send>(
        &self,
        pubkeys: &[Pubkey],
    ) -> Result<Vec<Option<T>>, Error> {
        async fn get_accounts<A: AccountDeserialize + Send>(
            client: &SolanaRpcClient,
            pubkeys: &[Pubkey],
        ) -> Result<Vec<Option<A>>, Error> {
            let accounts = client.get_multiple_accounts(pubkeys).await?;
            accounts
                .into_iter()
                .map(|maybe_account| {
                    maybe_account
                        .map(|account| A::try_deserialize(&mut account.data.as_ref()))
                        .transpose()
                        .map_err(Error::from)
                })
                .try_collect()
        }

        let accounts = stream::iter(pubkeys.to_vec())
            .chunks(MAX_ACCOUNTS_PER_REQUEST)
            .map(|key_chunk| async move { get_accounts::<T>(self, &key_chunk).await })
            .buffered(5)
            .try_collect::<Vec<Vec<Option<T>>>>()
            .await?
            .into_iter()
            .flatten()
            .collect_vec();
        Ok(accounts)
    }
}

#[async_trait::async_trait]
impl GetAnchorAccount for Client {
    async fn anchor_account<T: AccountDeserialize>(
        &self,
        pubkey: &keypair::Pubkey,
    ) -> Result<T, Error> {
        self.solana_client.anchor_account(pubkey).await
    }
    async fn anchor_accounts<T: AccountDeserialize + Send>(
        &self,
        pubkeys: &[Pubkey],
    ) -> Result<Vec<Option<T>>, Error> {
        self.solana_client.anchor_accounts(pubkeys).await
    }
}

impl Client {
    /// Build a client from explicit RPC and certificate-service URLs.
    ///
    /// No environment or moniker resolution happens here: turning user input
    /// (monikers, `*_MAINNET_URL` / `*_DEVNET_URL` env overrides) into concrete
    /// URLs is the consuming application's responsibility. `TryFrom<&str>`
    /// offers a moniker shorthand against the built-in defaults, but
    /// environment overrides belong in the binary.
    pub fn new(rpc_url: &str, cert_url: &str) -> Result<Self, Error> {
        let das_client = Arc::new(DasClient::with_base_url(rpc_url)?);
        let solana_client = Arc::new(SolanaRpcClient::new(rpc_url.to_string()));
        let cert_client = Arc::new(CertClient::new(cert_url, None)?);
        Ok(Self {
            solana_client,
            das_client,
            cert_client,
        })
    }
}

impl TryFrom<&str> for Client {
    type Error = Error;
    /// Resolve a moniker (`"m"`, `"mainnet-beta"`, `"d"`, `"devnet"`) or a raw
    /// URL to the built-in default endpoints and build a client. Environment
    /// overrides are intentionally not read here — see [`Client::new`].
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        let rpc_url = match value {
            "m" | "mainnet-beta" => SOLANA_URL_MAINNET,
            "d" | "devnet" => SOLANA_URL_DEVNET,
            url => url,
        };
        let cert_url = match value {
            "d" | "devnet" => CERT_URL_DEVNET,
            url if is_devnet(url) => CERT_URL_DEVNET,
            _ => CERT_URL_MAINNET,
        };
        Self::new(rpc_url, cert_url)
    }
}

impl AsRef<SolanaRpcClient> for Client {
    fn as_ref(&self) -> &SolanaRpcClient {
        &self.solana_client
    }
}

impl AsRef<DasClient> for Client {
    fn as_ref(&self) -> &DasClient {
        &self.das_client
    }
}

impl AsRef<CertClient> for Client {
    fn as_ref(&self) -> &CertClient {
        &self.cert_client
    }
}

/// Parameters for the DAS `searchAssets` RPC method.
#[derive(
    serde::Serialize, Default, Debug, Clone, std::hash::Hash, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "camelCase")]
pub struct DasSearchAssetsParams {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub creator_verified: bool,
    #[serde(
        with = "keypair::serde_opt_pubkey",
        skip_serializing_if = "Option::is_none"
    )]
    pub creator_address: Option<Pubkey>,
    #[serde(
        with = "keypair::serde_opt_pubkey",
        skip_serializing_if = "Option::is_none"
    )]
    pub owner_address: Option<Pubkey>,
    #[serde(skip_serializing_if = "is_zero")]
    pub page: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub limit: u32,
}

impl DasSearchAssetsParams {
    /// Build search params that find assets owned by `owner_address` and
    /// created by `creator_address`.
    pub fn for_owner(owner_address: Pubkey, creator_address: Pubkey) -> Self {
        Self {
            owner_address: Some(owner_address),
            creator_address: Some(creator_address),
            creator_verified: true,
            page: 1,
            ..Default::default()
        }
    }
}

/// Errors from DAS RPC requests.
#[derive(Debug, thiserror::Error)]
pub enum DasClientError {
    #[error("jsonrpc: {0}")]
    Rpc(#[from] jsonrpc_client::Error<reqwest::Error>),
    #[error("json error {0}")]
    Json(#[from] serde_json::Error),
    #[error("missing response key {0}")]
    MissingKey(String),
}

impl From<reqwest::Error> for DasClientError {
    fn from(value: reqwest::Error) -> Self {
        jsonrpc_client::Error::from(value).into()
    }
}

impl From<JsonRpcError> for DasClientError {
    fn from(value: JsonRpcError) -> Self {
        Self::from(jsonrpc_client::Error::JsonRpc(value))
    }
}

impl DasClientError {
    /// Returns `true` if the error indicates a missing on-chain record.
    pub fn is_account_not_found(&self) -> bool {
        match self {
            Self::Rpc(jsonrpc_client::Error::JsonRpc(jsonrpc_client::JsonRpcError {
                message,
                ..
            })) => message.starts_with("Database Error: RecordNotFound"),
            _other => false,
        }
    }

    /// Construct a `MissingKey` error for a response field that was expected but absent.
    pub fn missing_response_key<S: ToString>(v: S) -> Self {
        Self::MissingKey(v.to_string())
    }
}

#[jsonrpc_client::api]
pub trait DAS {}

static USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"),);

/// Digital Asset Standard API client for compressed NFT lookups.
#[jsonrpc_client::implement(DAS)]
#[derive(Debug, Clone)]
pub struct DasClient {
    inner: reqwest::Client,
    base_url: reqwest::Url,
}

impl Default for DasClient {
    fn default() -> Self {
        // safe to unwrap
        Self::with_base_url(SOLANA_URL_MAINNET).unwrap()
    }
}

impl DasClient {
    /// Create a DAS client targeting the given Solana RPC URL.
    pub fn with_base_url(url: &str) -> Result<Self, Error> {
        let client = reqwest::Client::new();
        let base_url = url.parse().map_err(DecodeError::from)?;
        Ok(Self {
            inner: client,
            base_url,
        })
    }

    /// Fetch a single asset by its on-chain address.
    #[instrument(skip(self), level = "trace")]
    pub async fn get_asset(&self, address: &Pubkey) -> Result<asset::Asset, DasClientError> {
        let body = jsonrpc_client::Request::new_v2("getAsset")
            .with_argument("id".to_string(), address.to_string())?
            .serialize()?;

        let response = Result::from(
            SendRequest::send_request::<asset::Asset>(self, self.base_url.clone(), body)
                .await?
                .payload,
        )?;
        Ok(response)
    }

    /// Fetch multiple assets in a single RPC call.
    #[instrument(skip(self), level = "trace")]
    pub async fn get_asset_batch(
        &self,
        addresses: &[Pubkey],
    ) -> Result<Vec<asset::Asset>, DasClientError> {
        let body = jsonrpc_client::Request::new_v2("getAssetBatch")
            .with_argument(
                "ids".to_string(),
                addresses.iter().map(ToString::to_string).collect_vec(),
            )?
            .serialize()?;

        let response = Result::from(
            SendRequest::send_request::<Vec<asset::Asset>>(self, self.base_url.clone(), body)
                .await?
                .payload,
        )?;
        Ok(response)
    }

    /// Fetch the Merkle proof for a compressed asset.
    #[instrument(skip(self), level = "trace")]
    pub async fn get_asset_proof(
        &self,
        address: &Pubkey,
    ) -> Result<asset::AssetProof, DasClientError> {
        let body = jsonrpc_client::Request::new_v2("getAssetProof")
            .with_argument("id".to_string(), address.to_string())?
            .serialize()?;

        let response = Result::from(
            SendRequest::send_request::<asset::AssetProof>(self, self.base_url.clone(), body)
                .await?
                .payload,
        )?;
        Ok(response)
    }

    /// Fetch Merkle proofs for multiple compressed assets in one call.
    #[instrument(skip(self), level = "trace")]
    pub async fn get_asset_proof_batch(
        &self,
        addresses: &[Pubkey],
    ) -> Result<Vec<asset::AssetProof>, DasClientError> {
        let body = jsonrpc_client::Request::new_v2("getAssetProofBatch")
            .with_argument(
                "ids".to_string(),
                addresses.iter().map(ToString::to_string).collect_vec(),
            )?
            .serialize()?;

        let mut response = Result::from(
            SendRequest::send_request::<HashMap<String, asset::AssetProof>>(
                self,
                self.base_url.clone(),
                body,
            )
            .await?
            .payload,
        )?;

        let result = addresses
            .iter()
            .map(|pubkey| {
                response
                    .remove(&pubkey.to_string())
                    .ok_or_else(|| DasClientError::missing_response_key(pubkey.to_string()))
            })
            .try_collect()?;

        Ok(result)
    }

    /// Search for assets matching the given filter parameters.
    #[instrument(skip(self, params), level = "trace")]
    pub async fn search_assets(
        &self,
        params: DasSearchAssetsParams,
    ) -> Result<asset::AssetPage, DasClientError> {
        let params =
            serde_json::to_value(params).map(|value| value.as_object().unwrap().to_owned())?;
        let mut body = jsonrpc_client::Request::new_v2("searchAssets");
        body.params = jsonrpc_client::Params::ByName(params.to_owned());
        let response = Result::from(
            SendRequest::send_request::<asset::AssetPage>(
                self,
                self.base_url.clone(),
                body.serialize()?,
            )
            .await?
            .payload,
        )?;
        Ok(response)
    }
}

#[async_trait::async_trait]
impl jsonrpc_client::SendRequest for DasClient {
    type Error = reqwest::Error;
    async fn send_request<P>(
        &self,
        endpoint: jsonrpc_client::Url,
        body: String,
    ) -> Result<jsonrpc_client::Response<P>, Self::Error>
    where
        P: serde::de::DeserializeOwned,
    {
        self.inner
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .body(body)
            .send()
            .await?
            .json()
            .await
    }
}

/// gRPC config service clients for querying IoT and Mobile hotspot metadata.
pub mod config {
    use super::*;
    use crate::{
        dao::SubDao,
        hotspot::{HotspotInfo, HotspotMode, MobileDeviceType},
    };
    use helium_proto::Message;
    use std::{collections::HashMap, time::Duration};
    use stream::BoxStream;
    use tonic::transport::{Channel, ClientTlsConfig, Endpoint, Uri};

    /// gRPC connection timeout.
    pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
    /// gRPC request timeout.
    pub const RPC_TIMEOUT: Duration = Duration::from_secs(10);
    /// TCP keepalive interval for gRPC connections.
    pub const RPC_TCP_KEEPALIVE: Duration = Duration::from_secs(100);

    trait MessageSign {
        /// Sign the given message
        fn sign<K: AsRef<helium_crypto::Keypair>>(&mut self, keypair: K) -> Result<(), Error>;
    }

    trait MessageVerify {
        fn verify(&self, address: &helium_crypto::PublicKey) -> Result<(), Error>;
    }

    macro_rules! impl_message_sign {
        ($type: ty) => {
            impl MessageSign for $type {
                fn sign<K>(&mut self, keypair: K) -> Result<(), Error>
                where
                    K: AsRef<helium_crypto::Keypair>,
                {
                    use helium_crypto::Sign as _;
                    self.signature = keypair.as_ref().sign(&self.encode_to_vec())?;
                    Ok(())
                }
            }
        };
    }

    macro_rules! impl_message_verify {
        ($type: ty) => {
            impl MessageVerify for $type {
                fn verify(&self, pub_key: &helium_crypto::PublicKey) -> Result<(), Error> {
                    use helium_crypto::Verify as _;
                    let mut _msg = self.clone();
                    _msg.signature = vec![];
                    let buf = _msg.encode_to_vec();
                    pub_key.verify(&buf, &self.signature).map_err(Error::from)
                }
            }
        };
    }

    fn channel_for_uri(uri: &str) -> Result<Channel, Error> {
        let uri: Uri = uri
            .parse()
            .map_err(|_| DecodeError::other(format!("invalid config url: {uri}")))?;
        let domain = uri
            .host()
            .ok_or_else(|| DecodeError::other(format!("no host in url: {uri}")))? // &str
            .to_owned();
        let is_tls = uri.scheme_str() == Some("https");
        let endpoint = Endpoint::from(uri)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(RPC_TIMEOUT)
            .tcp_keepalive(Some(RPC_TCP_KEEPALIVE));
        let endpoint = if is_tls {
            let tls_config = ClientTlsConfig::new()
                .domain_name(domain)
                .with_native_roots();
            endpoint.tls_config(tls_config)?
        } else {
            endpoint
        };
        Ok(endpoint.connect_lazy())
    }

    /// Unified config client for either the IoT or Mobile sub-DAO.
    #[derive(Clone)]
    pub enum Client {
        /// IoT config service client.
        Iot(iot::Client),
        /// Mobile config service client.
        Mobile(mobile::Client),
    }

    impl Client {
        /// Create a config client for the given sub-DAO.
        pub fn for_subdao(
            subdao: SubDao,
            config: &str,
            address: helium_crypto::PublicKey,
            keypair: Arc<helium_crypto::Keypair>,
        ) -> Result<Self, Error> {
            let result = match subdao {
                SubDao::Iot => Self::Iot(iot::Client::new(config, address, keypair)?),
                SubDao::Mobile => Self::Mobile(mobile::Client::new(config, address, keypair)?),
            };
            Ok(result)
        }

        /// Look up hotspot info for a single address.
        pub async fn info(
            &mut self,
            address: &helium_crypto::PublicKey,
        ) -> Result<Option<HotspotInfo>, Error> {
            match self {
                Self::Iot(client) => client.info(address).await,
                Self::Mobile(client) => client.info(address).await,
            }
        }

        /// Look up hotspot info for multiple addresses.
        pub async fn batch_info(
            &mut self,
            addresses: &[helium_crypto::PublicKey],
        ) -> Result<HashMap<helium_crypto::PublicKey, HotspotInfo>, Error> {
            match self {
                Self::Iot(client) => client.batch_info(addresses).await,
                Self::Mobile(client) => client.batch_info(addresses).await,
            }
        }

        /// Stream hotspot info updated since the given unix timestamp.
        pub async fn stream_info_since(
            &mut self,
            updated_since: u64,
        ) -> Result<
            BoxStream<'_, Result<(helium_crypto::PublicKey, Option<HotspotInfo>), Error>>,
            Error,
        > {
            match self {
                Self::Iot(client) => client.stream_info_since(updated_since).await,
                Self::Mobile(client) => client.stream_info_since(updated_since).await,
            }
        }

        /// Stream batches of hotspot info updated since the given unix timestamp.
        pub async fn stream_batch_info_since(
            &mut self,
            updated_since: u64,
            batch_size: u32,
        ) -> Result<
            BoxStream<'_, Result<Vec<(helium_crypto::PublicKey, Option<HotspotInfo>)>, Error>>,
            Error,
        > {
            match self {
                Self::Iot(client) => {
                    client
                        .stream_batch_info_since(updated_since, batch_size)
                        .await
                }
                Self::Mobile(client) => {
                    client
                        .stream_batch_info_since(updated_since, batch_size)
                        .await
                }
            }
        }
    }

    /// IoT config service gateway client.
    pub mod iot {
        use super::*;
        use helium_proto::services::iot_config::{
            GatewayClient, GatewayInfo, GatewayInfoReqV1, GatewayInfoResV1, GatewayInfoStreamReqV1,
            GatewayInfoStreamResV1,
        };

        impl_message_sign!(GatewayInfoReqV1);
        impl_message_sign!(GatewayInfoStreamReqV1);
        impl_message_verify!(GatewayInfoResV1);
        impl_message_verify!(GatewayInfoStreamResV1);

        /// IoT gateway config service client.
        #[derive(Clone)]
        pub struct Client {
            keypair: Arc<helium_crypto::Keypair>,
            client: GatewayClient<Channel>,
            address: helium_crypto::PublicKey,
        }

        impl Client {
            /// Connect to the IoT config service at the given URI.
            pub fn new(
                uri: &str,
                address: helium_crypto::PublicKey,
                keypair: Arc<helium_crypto::Keypair>,
            ) -> Result<Self, Error> {
                let channel = channel_for_uri(uri)?;
                let client = GatewayClient::new(channel);
                Ok(Self {
                    client,
                    address,
                    keypair,
                })
            }

            /// Look up a single IoT hotspot by its public key.
            pub async fn info(
                &mut self,
                address: &helium_crypto::PublicKey,
            ) -> Result<Option<HotspotInfo>, Error> {
                let mut req = GatewayInfoReqV1 {
                    signer: self.keypair.public_key().into(),
                    address: address.into(),
                    signature: vec![],
                };
                req.sign(&self.keypair)?;
                match self.client.info(req).await {
                    Ok(resp) => {
                        let inner = resp.into_inner();
                        inner.verify(&self.address)?;
                        info_from_res_v1(inner)
                    }
                    Err(status) if status.code() == tonic::Code::NotFound => Ok(None),
                    Err(err) => Err(err.into()),
                }
            }

            /// Look up IoT hotspot info for multiple public keys.
            pub async fn batch_info(
                &mut self,
                addresses: &[helium_crypto::PublicKey],
            ) -> Result<HashMap<helium_crypto::PublicKey, HotspotInfo>, Error> {
                stream::iter(addresses.to_vec())
                    .map(|address| {
                        let address = address.clone();
                        let mut client = self.clone();
                        async move {
                            let info = client.info(&address).await?;
                            Ok::<_, Error>(info.map(|info| (address, info)))
                        }
                    })
                    .buffered(10)
                    .try_filter_map(|maybe_tuple| async move { Ok(maybe_tuple) })
                    .try_collect()
                    .await
            }

            /// Stream IoT hotspot info, one entry at a time.
            pub async fn stream_info_since(
                &mut self,
                _updated_since: u64,
            ) -> Result<
                BoxStream<'_, Result<(helium_crypto::PublicKey, Option<HotspotInfo>), Error>>,
                Error,
            > {
                let streaming = self.stream_batch_info_since(_updated_since, 1000).await?;
                let streaming = streaming
                    .map_ok(|batch| stream::iter(batch.into_iter().map(Ok)))
                    .try_flatten();

                Ok(streaming.boxed())
            }

            /// Stream IoT hotspot info in batches of `batch_size`.
            pub async fn stream_batch_info_since(
                &mut self,
                _updated_since: u64,
                batch_size: u32,
            ) -> Result<
                BoxStream<'_, Result<Vec<(helium_crypto::PublicKey, Option<HotspotInfo>)>, Error>>,
                Error,
            > {
                let mut req = GatewayInfoStreamReqV1 {
                    signer: self.keypair.public_key().into(),
                    batch_size,
                    signature: vec![],
                };
                req.sign(&self.keypair)?;
                let streaming = self.client.info_stream(req).await?.into_inner();
                let streaming = streaming.map_err(Error::from).and_then(|res| {
                    let address = self.address.clone();
                    async move {
                        res.verify(&address)?;
                        res.gateways
                            .into_iter()
                            .map(info_from_info)
                            .collect::<Result<Vec<_>, _>>()
                    }
                });

                Ok(streaming.boxed())
            }
        }

        fn info_from_res_v1(res: GatewayInfoResV1) -> Result<Option<HotspotInfo>, Error> {
            let Some(info) = res.info else {
                return Ok(None);
            };
            info_from_info(info).map(|(_, maybe_info)| maybe_info)
        }

        fn info_from_info(
            info: GatewayInfo,
        ) -> Result<(helium_crypto::PublicKey, Option<HotspotInfo>), Error> {
            let address = info.address.try_into()?;
            let Some(metadata) = info.metadata else {
                return Ok((address, None));
            };

            let mode = if info.is_full_hotspot {
                HotspotMode::Full
            } else {
                HotspotMode::DataOnly
            };
            Ok((
                address,
                Some(HotspotInfo::Iot {
                    mode,
                    gain: Some(rust_decimal::Decimal::new(metadata.gain.into(), 1)),
                    elevation: Some(metadata.elevation),
                    location: metadata.location.parse().ok(),
                    location_asserts: 0,
                }),
            ))
        }
    }

    /// Mobile config service gateway client.
    pub mod mobile {
        use super::*;
        use helium_proto::services::mobile_config::{
            DeviceType, DeviceTypeV2, GatewayClient, GatewayInfoBatchReqV1, GatewayInfoReqV1,
            GatewayInfoResV2, GatewayInfoStreamReqV4, GatewayInfoStreamResV2,
            GatewayInfoStreamResV4, GatewayInfoV2, GatewayInfoV4,
        };

        impl_message_sign!(GatewayInfoReqV1);
        impl_message_sign!(GatewayInfoStreamReqV4);
        impl_message_sign!(GatewayInfoBatchReqV1);
        impl_message_verify!(GatewayInfoResV2);
        impl_message_verify!(GatewayInfoStreamResV2);
        impl_message_verify!(GatewayInfoStreamResV4);

        /// Mobile gateway config service client.
        #[derive(Clone)]
        pub struct Client {
            keypair: Arc<helium_crypto::Keypair>,
            client: GatewayClient<Channel>,
            address: helium_crypto::PublicKey,
        }

        impl Client {
            /// Connect to the Mobile config service at the given URI.
            pub fn new(
                uri: &str,
                address: helium_crypto::PublicKey,
                keypair: Arc<helium_crypto::Keypair>,
            ) -> Result<Self, Error> {
                let channel = channel_for_uri(uri)?;
                let client = GatewayClient::new(channel);
                Ok(Self {
                    client,
                    address,
                    keypair,
                })
            }

            /// Look up a single Mobile hotspot by its public key.
            pub async fn info(
                &mut self,
                address: &helium_crypto::PublicKey,
            ) -> Result<Option<HotspotInfo>, Error> {
                let mut req = GatewayInfoReqV1 {
                    signer: self.keypair.public_key().into(),
                    address: address.into(),
                    signature: vec![],
                };
                req.sign(&self.keypair)?;
                match self.client.info_v2(req).await {
                    Ok(resp) => {
                        let inner = resp.into_inner();
                        inner.verify(&self.address)?;
                        info_from_res_v2(inner)
                    }
                    Err(status) if status.code() == tonic::Code::NotFound => Ok(None),
                    Err(err) => Err(err.into()),
                }
            }

            /// Look up Mobile hotspot info for multiple public keys.
            pub async fn batch_info(
                &mut self,
                addresses: &[helium_crypto::PublicKey],
            ) -> Result<HashMap<helium_crypto::PublicKey, HotspotInfo>, Error> {
                let mut req = GatewayInfoBatchReqV1 {
                    batch_size: 1000,
                    addresses: addresses.iter().map(|address| address.to_vec()).collect(),
                    signer: self.keypair.public_key().into(),
                    signature: vec![],
                };
                req.sign(&self.keypair)?;

                let address = self.address.clone();
                self.client
                    .info_batch_v2(req)
                    .await?
                    .into_inner()
                    .map_err(Error::from)
                    .and_then(move |res| {
                        let address = address.clone();
                        async move {
                            res.verify(&address)?;
                            res.gateways
                                .into_iter()
                                .map(info_from_info_v2)
                                .filter_map_ok(|(address, maybe_info)| {
                                    maybe_info.map(|info| (address, info))
                                })
                                .collect::<Result<Vec<_>, _>>()
                        }
                    })
                    .try_concat()
                    .await
                    .map(|vec| vec.into_iter().collect())
            }

            /// Stream Mobile hotspot info updated since the given unix timestamp.
            pub async fn stream_info_since(
                &mut self,
                updated_since: u64,
            ) -> Result<
                BoxStream<'_, Result<(helium_crypto::PublicKey, Option<HotspotInfo>), Error>>,
                Error,
            > {
                let streaming = self.stream_batch_info_since(updated_since, 1000).await?;
                let streaming = streaming
                    .map_ok(|batch| stream::iter(batch.into_iter().map(Ok)))
                    .try_flatten();

                Ok(streaming.boxed())
            }

            /// Stream Mobile hotspot info in batches using the V4 protocol.
            pub async fn stream_batch_info_since(
                &mut self,
                updated_since: u64,
                batch_size: u32,
            ) -> Result<
                BoxStream<'_, Result<Vec<(helium_crypto::PublicKey, Option<HotspotInfo>)>, Error>>,
                Error,
            > {
                let mut req = GatewayInfoStreamReqV4 {
                    signer: self.keypair.public_key().into(),
                    batch_size,
                    min_updated_at: updated_since,
                    ..Default::default()
                };
                req.sign(&self.keypair)?;
                let streaming = self.client.info_stream_v4(req).await?.into_inner();
                let streaming = streaming.map_err(Error::from).and_then(|res| {
                    let address = self.address.clone();
                    async move {
                        res.verify(&address)?;
                        res.gateways
                            .into_iter()
                            .map(info_from_info_v4)
                            .collect::<Result<Vec<_>, _>>()
                    }
                });

                Ok(streaming.boxed())
            }
        }

        fn info_from_res_v2(res: GatewayInfoResV2) -> Result<Option<HotspotInfo>, Error> {
            let Some(info) = res.info else {
                return Ok(None);
            };
            info_from_info_v2(info).map(|(_, maybe_info)| maybe_info)
        }

        fn info_from_info_v2(
            info: GatewayInfoV2,
        ) -> Result<(helium_crypto::PublicKey, Option<HotspotInfo>), Error> {
            let address = info.address.try_into()?;

            let (device_type, mode) = match DeviceType::try_from(info.device_type)
                .map_err(DecodeError::from)?
            {
                DeviceType::Cbrs => (MobileDeviceType::Cbrs, HotspotMode::Full),
                DeviceType::WifiIndoor => (MobileDeviceType::WifiIndoor, HotspotMode::Full),
                DeviceType::WifiOutdoor => (MobileDeviceType::WifiOutdoor, HotspotMode::Full),
                DeviceType::WifiDataOnly => (MobileDeviceType::WifiDataOnly, HotspotMode::DataOnly),
            };

            let (location, deployment_info) = info
                .metadata
                .map(|metadata| {
                    (
                        metadata.location.parse().ok(),
                        metadata.deployment_info.map(Into::into),
                    )
                })
                .unwrap_or((None, None));

            Ok((
                address,
                Some(HotspotInfo::Mobile {
                    device_type,
                    mode,
                    location,
                    location_asserts: 0,
                    deployment_info,
                    created_at: info.created_at,
                    updated_at: info.updated_at,
                    location_changed_at: 0, // Not available in V2
                    owner: None,
                    owner_changed_at: 0,
                }),
            ))
        }

        fn info_from_info_v4(
            info: GatewayInfoV4,
        ) -> Result<(helium_crypto::PublicKey, Option<HotspotInfo>), Error> {
            use std::str::FromStr;
            let address = info.address.try_into()?;

            let (device_type, mode) = match DeviceTypeV2::try_from(info.device_type)
                .map_err(DecodeError::from)?
            {
                DeviceTypeV2::Indoor => (MobileDeviceType::WifiIndoor, HotspotMode::Full),
                DeviceTypeV2::Outdoor => (MobileDeviceType::WifiOutdoor, HotspotMode::Full),
                DeviceTypeV2::DataOnly => (MobileDeviceType::WifiDataOnly, HotspotMode::DataOnly),
            };

            let (location, location_changed_at, deployment_info) = info
                .metadata
                .map(|metadata| {
                    let (location, location_changed_at) = metadata
                        .location_info
                        .map(|loc| (loc.location.parse().ok(), loc.location_changed_at))
                        .unwrap_or((None, 0));
                    (
                        location,
                        location_changed_at,
                        metadata.deployment_info.map(Into::into),
                    )
                })
                .unwrap_or((None, 0, None));

            let owner = if info.owner.is_empty() {
                None
            } else {
                Some(Pubkey::from_str(&info.owner).map_err(DecodeError::from)?)
            };

            Ok((
                address,
                Some(HotspotInfo::Mobile {
                    device_type,
                    mode,
                    location,
                    location_asserts: info.num_location_asserts as u16,
                    deployment_info,
                    created_at: info.created_at,
                    updated_at: info.updated_at,
                    location_changed_at,
                    owner,
                    owner_changed_at: info.owner_changed_at,
                }),
            ))
        }
    }
}
