use std::{
    borrow::BorrowMut,
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use coinshift::{
    miner::{self, Miner},
    node::{self, FatalErrorTx, L1PaymentSearch, Node},
    parent_chain_rpc::{self, ParentChainRpcClient},
    state,
    types::{
        self, Address, Authorization, AuthorizedTransaction, Coinbase,
        FilledTransaction, NonZeroBitcoinBlockHash, OutPoint, Output,
        ParentChainType, SwapId, SwapState, SwapTxId, Transaction, TxData,
        Txid,
        authorization::{self, SigningKey},
        proto::mainchain::{
            self,
            generated::{
                GetChainTipRequest, block_producer_service_server,
                mining_service_server,
                validator_service_client::ValidatorServiceClient,
                validator_service_server, wallet_service_server,
            },
        },
    },
    wallet::{self, Wallet},
};
use fallible_iterator::FallibleIterator as _;
use futures::StreamExt;
use parking_lot::RwLock;
use rustreexo::accumulator::proof::Proof;
use tokio::{spawn, sync::RwLock as TokioRwLock, task::JoinHandle};
use tokio_util::task::LocalPoolHandle;
use tonic_health::{
    ServingStatus,
    pb::{HealthCheckRequest, health_client::HealthClient},
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Authorization(#[from] authorization::Error),
    #[error(transparent)]
    ComputeMerkleRoot(#[from] coinshift::types::ComputeMerkleRootError),
    #[error("CUSF mainchain proto error")]
    CusfMainchain(#[from] coinshift::types::proto::Error),
    #[error("io error")]
    Io(#[from] std::io::Error),
    #[error("Invalid mainchain gRPC TLS config")]
    MainchainTls(#[source] tonic::transport::Error),
    #[error("miner error")]
    Miner(#[from] miner::Error),
    #[error("node error")]
    Node(#[source] Box<node::Error>),
    #[error("No CUSF mainchain wallet client")]
    NoCusfMainchainWalletClient,
    #[error("Failed to request mainchain ancestor info for {block_hash}")]
    RequestMainchainAncestorInfos { block_hash: NonZeroBitcoinBlockHash },
    #[error(transparent)]
    Utreexo(#[from] coinshift::types::UtreexoError),
    #[error("Unable to verify existence of CUSF mainchain service(s) at {url}")]
    VerifyMainchainServices {
        url: Box<url::Url>,
        source: Box<tonic::Status>,
    },
    #[error("wallet error")]
    Wallet(#[from] wallet::Error),
    #[error("L1 config validation failed")]
    L1ConfigValidation(#[from] coinshift::parent_chain_rpc::Error),
    #[error("state error")]
    State(#[source] Box<state::Error>),
    #[error("Unable to get the L1 payment proof from the L1 node")]
    GetL1PaymentProof(#[source] parent_chain_rpc::Error),
    #[error("No L1 payment is known for swap {swap_id}")]
    NoL1Payment { swap_id: SwapId },
    #[error("No L1 RPC config for {parent_chain:?}")]
    NoL1RpcConfig { parent_chain: ParentChainType },
    #[error("No locked outputs for swap {swap_id}")]
    NoSwapEscrow { swap_id: SwapId },
    #[error("The L1 payment commits to {committed}, not to {requested}")]
    WrongSwapClaimer {
        committed: Address,
        requested: Address,
    },
}

impl From<state::Error> for Error {
    fn from(err: state::Error) -> Self {
        Self::State(Box::new(err))
    }
}

impl From<node::Error> for Error {
    fn from(err: node::Error) -> Self {
        Self::Node(Box::new(err))
    }
}

fn update_wallet(
    node: &Node<MainchainTransport>,
    wallet: &Wallet,
) -> Result<(), Error> {
    tracing::trace!("starting wallet update");
    // Coins on a lookahead address move the lookahead, and the new addresses
    // can hold coins too.
    while scan_wallet_addresses(node, wallet)? {}
    let addresses = wallet.get_addresses()?;
    let confirmed: HashSet<OutPoint> =
        wallet.get_utxos()?.into_keys().collect();
    let (unconfirmed, mempool_spent) =
        node.get_mempool_view(&addresses, &confirmed)?;
    wallet.set_mempool_view(&unconfirmed, &mempool_spent)?;
    tracing::debug!("finished wallet update");
    Ok(())
}

/// Returns true if the wallet derived new addresses to scan.
fn scan_wallet_addresses(
    node: &Node<MainchainTransport>,
    wallet: &Wallet,
) -> Result<bool, Error> {
    let addresses = wallet.get_addresses()?;
    let utxos = node.get_utxos_by_addresses(&addresses)?;
    let mut coinbase_heights = HashMap::new();
    let mut deposit_main_heights = HashMap::new();
    {
        let rotxn = node.env().read_txn().map_err(node::Error::from)?;
        for outpoint in utxos.keys() {
            match outpoint {
                OutPoint::Coinbase { txid, vout: _ } => {
                    let height = node
                        .state()
                        .coinbase_height
                        .get(&rotxn, txid)
                        .map_err(|err| {
                            node::Error::from(state::Error::from(err))
                        })?;
                    coinbase_heights.insert(*txid, height);
                }
                OutPoint::Deposit(bitcoin::OutPoint { txid, vout: _ }) => {
                    let height = node
                        .state()
                        .deposit_mainchain_height
                        .get(&rotxn, txid)
                        .map_err(|err| {
                            node::Error::from(state::Error::from(err))
                        })?;
                    deposit_main_heights.insert(*txid, height);
                }
                OutPoint::Regular { .. }
                | OutPoint::UnsuccessfulWithdrawal { .. } => (),
            }
        }
    }
    let outpoints: Vec<_> = wallet.get_utxos()?.into_keys().collect();
    let spent: Vec<_> = node
        .get_spent_utxos(&outpoints)?
        .into_iter()
        .map(|(outpoint, spent_output)| (outpoint, spent_output.inpoint))
        .collect();
    let derived_new = wallet.sync_confirmed(
        &coinbase_heights,
        &deposit_main_heights,
        &utxos,
        &spent,
    )?;
    Ok(derived_new)
}

/// Update utxos & wallet
fn update(
    node: &Node<MainchainTransport>,
    utxos: &mut HashMap<OutPoint, Output>,
    wallet: &Wallet,
    spend_zero_conf_change: bool,
) -> Result<(), Error> {
    tracing::trace!("Updating wallet");
    let () = update_wallet(node, wallet)?;
    *utxos = spendable_utxos(wallet, spend_zero_conf_change)?;
    tracing::trace!("Updated wallet");
    Ok(())
}

/// The coins the wallet may put in a new transaction. It matches what
/// `Wallet::select_coins` takes under the same option.
fn spendable_utxos(
    wallet: &Wallet,
    spend_zero_conf_change: bool,
) -> Result<HashMap<OutPoint, Output>, Error> {
    let mut utxos = wallet.get_utxos()?;
    let spent = wallet.get_mempool_spent_utxos()?;
    if spend_zero_conf_change {
        utxos.extend(wallet.get_unconfirmed_utxos()?);
    }
    // A withdrawal output belongs to a bundle, and the state refuses a
    // transaction that spends one, so `select_coins` skips it too.
    utxos.retain(|outpoint, output| {
        !spent.contains(outpoint) && !output.content.is_withdrawal()
    });
    Ok(utxos)
}

struct ProtoSupport {
    block_producer: bool,
    miner: bool,
    wallet: bool,
}

/// A block that is ready to be blind merged mined
pub struct BlockTemplate {
    /// Bribe to offer for this block
    pub bribe: bitcoin::Amount,
    pub header: types::Header,
    pub body: types::Body,
    /// Fees collected by the transactions in the block
    pub fees: bitcoin::Amount,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub add_peers: HashSet<coinshift::types::net::PeerAddress>,
    pub datadir: PathBuf,
    pub mainchain_grpc_url: url::Url,
    /// Extra CA certificate (PEM) to trust for an `https` mainchain URL
    pub mainchain_grpc_ca_cert: Option<PathBuf>,
    pub mnemonic_seed_phrase_path: Option<PathBuf>,
    pub net_addr: SocketAddr,
    pub network: coinshift::types::Network,
    pub network_magic_override:
        Option<coinshift::net::peer_message::MagicBytes>,
    pub server_names: HashSet<String>,
    pub spend_zero_conf_change: bool,
    pub wallet_dir: PathBuf,
}

fn l1_rpc_config_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("coinshift")
        .join("l1_rpc_configs.json")
}

/// Connection to the mainchain node
pub type MainchainTransport =
    crate::path_prefix::PathPrefix<tonic::transport::Channel>;

#[derive(Clone)]
pub struct App {
    pub node: Arc<Node<MainchainTransport>>,
    pub wallet: Wallet,
    pub miner: Option<Arc<TokioRwLock<Miner<MainchainTransport>>>>,
    pub utxos: Arc<RwLock<HashMap<OutPoint, Output>>>,
    pub spend_zero_conf_change: bool,
    task: Arc<JoinHandle<()>>,
    swap_task: Arc<JoinHandle<()>>,
    pub transaction: Arc<RwLock<Transaction>>,
    pub runtime: Arc<tokio::runtime::Runtime>,
    pub local_pool: LocalPoolHandle,
}

impl App {
    async fn task(
        node: Arc<Node<MainchainTransport>>,
        utxos: Arc<RwLock<HashMap<OutPoint, Output>>>,
        wallet: Wallet,
        spend_zero_conf_change: bool,
    ) -> Result<(), Error> {
        // The mempool signal matters as much as the tip: a payment that a peer
        // sends appears without a block, and a coin that a transaction spends
        // leaves the spendable set the moment the mempool takes it.
        let mut changes =
            futures::stream::select(node.watch_state(), node.watch_mempool());
        while let Some(()) = changes.next().await {
            let () = update(
                &node,
                &mut utxos.write(),
                &wallet,
                spend_zero_conf_change,
            )?;
        }
        Ok(())
    }

    fn spawn_task(
        node: Arc<Node<MainchainTransport>>,
        utxos: Arc<RwLock<HashMap<OutPoint, Output>>>,
        wallet: Wallet,
        spend_zero_conf_change: bool,
        fatal_error_tx: FatalErrorTx,
    ) -> JoinHandle<()> {
        spawn(node::supervise(
            "Wallet",
            Self::task(node, utxos, wallet, spend_zero_conf_change),
            fatal_error_tx,
        ))
    }

    /// Update the L1 confirmations of swaps that wait for confirmations
    fn update_swap_confirmations(
        node: &Node<MainchainTransport>,
        l1_rpc_config_path: &Path,
    ) -> Result<(), Error> {
        let swaps = {
            let rotxn = node.env().read_txn().map_err(node::Error::from)?;
            node.state()
                .load_all_swaps(&rotxn)
                .map_err(node::Error::from)?
        };
        let mut updates = Vec::new();
        for swap in swaps {
            let SwapState::WaitingConfirmations(current_confirmations, _) =
                swap.state
            else {
                continue;
            };
            let no_l1_txid = match &swap.l1_txid {
                SwapTxId::Hash32(hash) => *hash == [0u8; 32],
                SwapTxId::Hash(bytes) => bytes.iter().all(|byte| *byte == 0),
            };
            if no_l1_txid {
                continue;
            }
            let Some(rpc_config) = parent_chain_rpc::load_rpc_config_from_path(
                l1_rpc_config_path,
                swap.parent_chain,
            ) else {
                continue;
            };
            let l1_txid_hex = swap.l1_txid.to_hex();
            let new_confirmations = match ParentChainRpcClient::new(rpc_config)
                .get_transaction_confirmations(&l1_txid_hex)
            {
                Ok(confirmations) => confirmations,
                // The L1 node can be down; the next check tries again.
                Err(err) => {
                    tracing::debug!(
                        swap_id = %swap.id,
                        l1_txid = %l1_txid_hex,
                        "Unable to get L1 confirmations: {err:#}"
                    );
                    continue;
                }
            };
            if new_confirmations > current_confirmations {
                updates.push((swap, new_confirmations));
            }
        }
        if updates.is_empty() {
            return Ok(());
        }
        let mut rwtxn = node
            .env()
            .write_txn()
            .map_err(|err| node::Error::DbEnv(err.into()))?;
        let state = node.state();
        let (Some(block_hash), Some(block_height)) = (
            state.try_get_tip(&rwtxn).map_err(node::Error::from)?,
            state.try_get_height(&rwtxn).map_err(node::Error::from)?,
        ) else {
            return Ok(());
        };
        for (swap, new_confirmations) in &updates {
            // A block can change the swap during the L1 query
            let Some(SwapState::WaitingConfirmations(..)) = state
                .get_swap(&rwtxn, &swap.id)
                .map_err(node::Error::from)?
                .map(|swap| swap.state)
            else {
                continue;
            };
            tracing::info!(
                swap_id = %swap.id,
                new_confirmations,
                required = swap.required_confirmations,
                "Updating swap confirmations"
            );
            state
                .update_swap_confirmations(
                    &mut rwtxn,
                    &swap.id,
                    *new_confirmations,
                    block_hash,
                    block_height,
                )
                .map_err(node::Error::from)?;
        }
        rwtxn
            .commit()
            .map_err(|err| node::Error::DbWrite(err.into()))?;
        Ok(())
    }

    /// Returns `true` if more L1 blocks remain to search
    fn search_l1_payments(
        node: &Node<MainchainTransport>,
        l1_rpc_config_path: &Path,
        search: &mut L1PaymentSearch,
    ) -> Result<bool, Error> {
        let Some(rpc_config) = parent_chain_rpc::load_rpc_config_from_path(
            l1_rpc_config_path,
            node.state().swap_parent_chain(),
        ) else {
            return Ok(false);
        };
        let more_blocks = node.search_l1_payments(search, rpc_config)?;
        Ok(more_blocks)
    }

    /// Send a `SwapClaim` for each swap that has a payment with sufficient
    /// confirmations. The payment names the address that gets the escrow, so
    /// any node can send the claim.
    fn claim_paid_swaps(
        node: &Node<MainchainTransport>,
        l1_rpc_config_path: &Path,
    ) -> Result<(), Error> {
        let mut swap_ids = Vec::new();
        {
            let state = node.state();
            let rotxn = node.env().read_txn().map_err(node::Error::from)?;
            for swap in state.load_all_swaps(&rotxn)? {
                match swap.state {
                    SwapState::ReadyToClaim => (),
                    SwapState::Pending
                    | SwapState::WaitingConfirmations(..)
                    | SwapState::Completed
                    | SwapState::Cancelled => continue,
                }
                let is_reserved_for_other = state
                    .live_swap_reservation(&rotxn, &swap)?
                    .is_some_and(|reservation| {
                        swap.l2_claimer_address != Some(reservation.claimer)
                    });
                if !is_reserved_for_other {
                    swap_ids.push(swap.id);
                }
            }
        }
        if swap_ids.is_empty() {
            return Ok(());
        }
        let claimed: HashSet<SwapId> = node
            .get_all_transactions()?
            .into_iter()
            .filter_map(|tx| match tx.transaction.data {
                TxData::SwapClaim { swap_id, .. } => Some(SwapId(swap_id)),
                TxData::Regular
                | TxData::SwapAccept { .. }
                | TxData::SwapCancel { .. }
                | TxData::SwapCreate { .. } => None,
            })
            .collect();
        for swap_id in swap_ids {
            if claimed.contains(&swap_id) {
                continue;
            }
            // One swap must not stop the claims of the others. The next check
            // tries again.
            match Self::claim_paid_swap(node, l1_rpc_config_path, swap_id) {
                Ok(txid) => tracing::info!(%swap_id, %txid, "Claimed a swap"),
                Err(err) => {
                    let err = anyhow::Error::from(err);
                    tracing::debug!(%swap_id, "Unable to claim swap: {err:#}");
                }
            }
        }
        Ok(())
    }

    fn claim_paid_swap(
        node: &Node<MainchainTransport>,
        l1_rpc_config_path: &Path,
        swap_id: SwapId,
    ) -> Result<Txid, Error> {
        let (transaction, _) =
            Self::swap_claim_tx(node, l1_rpc_config_path, swap_id, None, None)?;
        let txid = transaction.txid();
        // Any key can sign for the escrow in a claim
        let signing_key = SigningKey::new(&mut rand::rng());
        let signature =
            authorization::sign(rand::rng(), &signing_key, &transaction)?;
        let authorization = Authorization {
            verifying_key: signing_key.into(),
            signature,
        };
        let authorizations = vec![authorization; transaction.inputs.len()];
        let () = node.submit_transaction(AuthorizedTransaction {
            transaction,
            authorizations,
        })?;
        Ok(txid)
    }

    async fn swap_l1_task(
        node: Arc<Node<MainchainTransport>>,
        l1_rpc_config_path: PathBuf,
    ) -> Result<(), Error> {
        const CHECK_INTERVAL: std::time::Duration =
            std::time::Duration::from_secs(10);
        let l1_rpc_config_path = Arc::new(l1_rpc_config_path);
        let mut search = L1PaymentSearch::default();
        let mut more_blocks = false;
        loop {
            if !more_blocks {
                tokio::time::sleep(CHECK_INTERVAL).await;
            }
            let node = node.clone();
            let l1_rpc_config_path = l1_rpc_config_path.clone();
            // The L1 RPC client blocks
            (search, more_blocks) = tokio::task::spawn_blocking(move || {
                let () = Self::update_swap_confirmations(
                    &node,
                    &l1_rpc_config_path,
                )?;
                let more_blocks = Self::search_l1_payments(
                    &node,
                    &l1_rpc_config_path,
                    &mut search,
                )?;
                let () = Self::claim_paid_swaps(&node, &l1_rpc_config_path)?;
                Ok::<_, Error>((search, more_blocks))
            })
            .await
            .map_err(std::io::Error::other)??;
        }
    }

    fn spawn_swap_l1_task(
        node: Arc<Node<MainchainTransport>>,
        l1_rpc_config_path: PathBuf,
        fatal_error_tx: FatalErrorTx,
    ) -> JoinHandle<()> {
        spawn(node::supervise(
            "Swap L1 payments",
            Self::swap_l1_task(node, l1_rpc_config_path),
            fatal_error_tx,
        ))
    }

    async fn check_status_serving(
        client: &mut HealthClient<MainchainTransport>,
        service_name: &str,
    ) -> Result<bool, tonic::Status> {
        match client
            .check(HealthCheckRequest {
                service: service_name.to_string(),
            })
            .await
        {
            Ok(res) => {
                let expected_status = ServingStatus::Serving;
                let status = res.into_inner().status;

                let as_expected = status == expected_status as i32;
                if !as_expected {
                    tracing::warn!(
                        "Expected status {} for {}, got {}",
                        expected_status,
                        service_name,
                        status
                    );
                }
                Ok(as_expected)
            }
            Err(status) if status.code() == tonic::Code::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Returns `Ok(_)` iff validator service is available, and error if validator
    /// service is unavailable.
    async fn check_proto_support(
        transport: MainchainTransport,
    ) -> Result<ProtoSupport, tonic::Status> {
        let mut client = HealthClient::new(transport.clone());

        let block_producer_service_name =
            block_producer_service_server::SERVICE_NAME;
        let mining_service_name = mining_service_server::SERVICE_NAME;
        let validator_service_name = validator_service_server::SERVICE_NAME;
        let wallet_service_name = wallet_service_server::SERVICE_NAME;

        // The validator service MUST exist. We therefore error out here directly.
        match Self::check_status_serving(&mut client, validator_service_name)
            .await
        {
            Ok(true) => (),
            Ok(false) => {
                return Err(tonic::Status::aborted(format!(
                    "{validator_service_name} is not supported in mainchain client",
                )));
            }
            // Some proxies expose only the CUSF services. Call the validator
            // directly instead; the optional services count as missing.
            Err(health_err) => {
                tracing::warn!(
                    "Mainchain health service unavailable ({health_err}), calling {validator_service_name} directly"
                );
                let _tip = ValidatorServiceClient::new(transport)
                    .get_chain_tip(GetChainTipRequest {})
                    .await?;
                tracing::info!(
                    "Verified existence of {}",
                    validator_service_name
                );
                return Ok(ProtoSupport {
                    block_producer: false,
                    miner: false,
                    wallet: false,
                });
            }
        }

        tracing::info!("Verified existence of {}", validator_service_name);

        // The block producer, mining and wallet services are optional.
        let has_block_producer_service = Self::check_status_serving(
            &mut client,
            block_producer_service_name,
        )
        .await?;
        let has_mining_service =
            Self::check_status_serving(&mut client, mining_service_name)
                .await?;
        let has_wallet_service =
            Self::check_status_serving(&mut client, wallet_service_name)
                .await?;

        tracing::info!(
            %has_block_producer_service,
            %has_mining_service,
            %has_wallet_service,
            "Checked existence of {}, {}, {}",
            block_producer_service_name,
            mining_service_name,
            wallet_service_name,
        );
        let res = ProtoSupport {
            block_producer: has_block_producer_service,
            miner: has_mining_service,
            wallet: has_wallet_service,
        };
        Ok(res)
    }

    pub fn new(
        config: Config,
        fatal_error_tx: FatalErrorTx,
    ) -> Result<Self, Error> {
        let mut rng = rand::rng();
        // Node launches some tokio tasks for p2p networking, that is why we need a tokio runtime
        // here.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;

        let l1_rpc_config_path = l1_rpc_config_path();
        let () = parent_chain_rpc::validate_l1_config_file(
            &l1_rpc_config_path,
            ParentChainType::for_network(config.network),
        )?;

        let wallet = Wallet::new(&config.wallet_dir.join("wallet.mdb"))?;
        if let Some(seed_phrase_path) = &config.mnemonic_seed_phrase_path {
            let mnemonic = std::fs::read_to_string(seed_phrase_path)?;
            let () = wallet.set_seed_from_mnemonic(mnemonic.as_str(), "")?;
        }

        tracing::info!(
            "Connecting to mainchain at {}",
            config.mainchain_grpc_url
        );
        let rt_guard = runtime.enter();
        let mut endpoint = tonic::transport::channel::Channel::from_shared(
            format!("{}", config.mainchain_grpc_url),
        )
        .unwrap()
        .concurrency_limit(256);
        if config.mainchain_grpc_url.scheme() == "https" {
            let mut tls =
                tonic::transport::ClientTlsConfig::new().with_webpki_roots();
            if let Some(path) = &config.mainchain_grpc_ca_cert {
                tls = tls.ca_certificate(
                    tonic::transport::Certificate::from_pem(std::fs::read(
                        path,
                    )?),
                );
            }
            endpoint = endpoint.tls_config(tls).map_err(Error::MainchainTls)?;
        }
        let transport = crate::path_prefix::PathPrefix::new(
            endpoint.connect_lazy(),
            config.mainchain_grpc_url.path(),
        );
        let (
            cusf_mainchain,
            cusf_mainchain_miner,
            cusf_mainchain_wallet,
            cusf_mainchain_block_producer,
        ) = {
            let ProtoSupport {
                block_producer,
                miner,
                wallet,
            } = runtime
                .block_on(Self::check_proto_support(transport.clone()))
                .map_err(|err| Error::VerifyMainchainServices {
                    url: Box::new(config.mainchain_grpc_url.clone()),
                    source: Box::new(err),
                })?;
            let mining_client = if miner {
                Some(mainchain::MiningClient::new(transport.clone()))
            } else {
                None
            };
            let wallet_client = if wallet {
                Some(mainchain::WalletClient::new(transport.clone()))
            } else {
                None
            };
            let block_producer_client = if block_producer {
                Some(mainchain::BlockProducerClient::new(transport.clone()))
            } else {
                None
            };
            let validator_client = mainchain::ValidatorClient::new(transport);
            (
                validator_client,
                mining_client,
                wallet_client,
                block_producer_client,
            )
        };
        let miner = cusf_mainchain_wallet
            .clone()
            .map(|wallet| {
                Miner::new(
                    cusf_mainchain.clone(),
                    cusf_mainchain_miner.clone(),
                    wallet,
                )
            })
            .transpose()?;
        let local_pool = LocalPoolHandle::new(1);

        tracing::debug!("Instantiating node struct");
        let node = Node::new(
            coinshift::node::Config {
                add_peers: config.add_peers,
                bind_addr: config.net_addr,
                datadir: config.datadir,
                magic_bytes_override: config.network_magic_override,
                network: config.network,
                server_names: config.server_names,
            },
            cusf_mainchain,
            cusf_mainchain_block_producer,
            &mut rng,
            &runtime,
            fatal_error_tx.clone(),
        )?;
        let node = Arc::new(node);
        let spend_zero_conf_change = config.spend_zero_conf_change;
        let () = update_wallet(&node, &wallet)?;
        let utxos = Arc::new(RwLock::new(spendable_utxos(
            &wallet,
            spend_zero_conf_change,
        )?));
        let miner = miner.map(|miner| Arc::new(TokioRwLock::new(miner)));
        let task = Self::spawn_task(
            node.clone(),
            utxos.clone(),
            wallet.clone(),
            spend_zero_conf_change,
            fatal_error_tx.clone(),
        );
        let swap_task = Self::spawn_swap_l1_task(
            node.clone(),
            l1_rpc_config_path,
            fatal_error_tx,
        );
        drop(rt_guard);
        Ok(Self {
            node,
            wallet,
            miner,
            utxos,
            spend_zero_conf_change,
            task: Arc::new(task),
            swap_task: Arc::new(swap_task),
            transaction: Arc::new(RwLock::new(Transaction {
                inputs: vec![].into(),
                proof: Proof::default(),
                outputs: vec![].into(),
                data: types::TxData::Regular,
            })),
            runtime: Arc::new(runtime),
            local_pool,
        })
    }

    /// Update utxos & wallet
    fn update(&self) -> Result<(), Error> {
        update(
            self.node.as_ref(),
            &mut self.utxos.write(),
            &self.wallet,
            self.spend_zero_conf_change,
        )
    }

    /// Returns true if an outpoint is locked to a swap, so that only a
    /// SwapClaim transaction can spend it
    pub fn is_output_locked_to_swap(&self, outpoint: &OutPoint) -> bool {
        let rotxn = match self.node.env().read_txn() {
            Ok(rotxn) => rotxn,
            Err(err) => {
                tracing::warn!(?outpoint, "Unable to check swap lock: {err:#}");
                return false;
            }
        };
        match self.node.state().is_output_locked_to_swap(&rotxn, outpoint) {
            Ok(locked) => locked.is_some(),
            Err(err) => {
                tracing::warn!(?outpoint, "Unable to check swap lock: {err:#}");
                false
            }
        }
    }

    /// Regenerate proofs and submit transaction
    pub fn submit_transaction<Tx>(&self, tx: Tx) -> Result<(), Error>
    where
        Tx: BorrowMut<coinshift::types::AuthorizedTransaction>,
    {
        self.node.submit_transaction(tx)?;
        let () = self.update()?;
        Ok(())
    }

    /// Build a `SwapClaim` for `swap_id`, ready to sign.
    ///
    /// `l1_proof` is a borsh-encoded `L1PaymentProof`. If it is absent, the L1
    /// node in the L1 RPC config gives the proof for the recorded L1 txid.
    /// This calls the L1 node, so do not use it on an async thread.
    pub fn build_swap_claim(
        &self,
        swap_id: SwapId,
        l2_claimer_address: Option<Address>,
        l1_proof: Option<Vec<u8>>,
    ) -> Result<Transaction, Error> {
        let (tx, locked_utxos) = Self::swap_claim_tx(
            &self.node,
            &l1_rpc_config_path(),
            swap_id,
            l2_claimer_address,
            l1_proof,
        )?;
        // `Wallet::authorize` finds the address of each input in the wallet
        let _derived_new: bool = self.wallet.put_utxos(
            &HashMap::new(),
            &HashMap::new(),
            &locked_utxos,
        )?;
        Ok(tx)
    }

    /// A `SwapClaim` for `swap_id`, and the outputs that it spends
    fn swap_claim_tx(
        node: &Node<MainchainTransport>,
        l1_rpc_config_path: &Path,
        swap_id: SwapId,
        l2_claimer_address: Option<Address>,
        l1_proof: Option<Vec<u8>>,
    ) -> Result<(Transaction, HashMap<OutPoint, Output>), Error> {
        let state = node.state();
        let swap = {
            let rotxn = node.env().read_txn().map_err(node::Error::from)?;
            state
                .get_swap(&rotxn, &swap_id)?
                .ok_or(state::Error::SwapNotFound { swap_id })?
        };
        let proof = match l1_proof {
            Some(proof) => proof,
            None => {
                if swap.l1_txid == SwapTxId::Hash32([0; 32]) {
                    return Err(Error::NoL1Payment { swap_id });
                }
                let rpc_config = parent_chain_rpc::load_rpc_config_from_path(
                    l1_rpc_config_path,
                    swap.parent_chain,
                )
                .ok_or(Error::NoL1RpcConfig {
                    parent_chain: swap.parent_chain,
                })?;
                ParentChainRpcClient::new(rpc_config)
                    .get_l1_payment_proof(&swap.l1_txid.to_hex())
                    .map_err(Error::GetL1PaymentProof)?
                    .to_bytes()
            }
        };
        let recipient = {
            let rotxn = node.env().read_txn().map_err(node::Error::from)?;
            state
                .verify_l1_payment_proof_at_tip(&rotxn, &proof, &swap)?
                .claimer
        };
        if let Some(requested) = l2_claimer_address
            && requested != recipient
        {
            return Err(Error::WrongSwapClaimer {
                committed: recipient,
                requested,
            });
        }
        let locked_utxos = Self::swap_escrow_utxos(node, swap_id)?;
        let accumulator = node.get_tip_accumulator()?;
        let tx = Wallet::create_swap_claim_tx(
            &accumulator,
            swap_id,
            recipient,
            locked_utxos
                .iter()
                .map(|(outpoint, output)| (*outpoint, output.clone()))
                .collect(),
            swap.l2_recipient.is_none().then_some(recipient),
            proof,
        )?;
        Ok((tx, locked_utxos))
    }

    /// Build a `SwapCancel` for `swap_id`, ready to sign. The escrow, less
    /// `fee`, goes back to this wallet.
    pub fn build_swap_cancel(
        &self,
        swap_id: SwapId,
        fee: bitcoin::Amount,
    ) -> Result<Transaction, Error> {
        let locked_utxos = Self::swap_escrow_utxos(&self.node, swap_id)?;
        // `Wallet::authorize` finds the address of each input in the wallet
        let _derived_new: bool = self.wallet.put_utxos(
            &HashMap::new(),
            &HashMap::new(),
            &locked_utxos,
        )?;
        let accumulator = self.node.get_tip_accumulator()?;
        let tx = self.wallet.create_swap_cancel_tx(
            &accumulator,
            swap_id,
            locked_utxos.into_iter().collect(),
            fee,
        )?;
        Ok(tx)
    }

    /// The unspent `SwapPending` outputs of `swap_id`
    fn swap_escrow_utxos(
        node: &Node<MainchainTransport>,
        swap_id: SwapId,
    ) -> Result<HashMap<OutPoint, Output>, Error> {
        let locked_utxos: HashMap<OutPoint, Output> = node
            .get_all_utxos()?
            .into_iter()
            .filter(|(_, output)| match &output.content {
                types::OutputContent::SwapPending {
                    swap_id: locked_swap_id,
                    ..
                } => *locked_swap_id == swap_id.0,
                types::OutputContent::Value(_)
                | types::OutputContent::Withdrawal { .. } => false,
            })
            .collect();
        if locked_utxos.is_empty() {
            return Err(Error::NoSwapEscrow { swap_id });
        }
        Ok(locked_utxos)
    }

    pub fn sign_and_send(&self, tx: Transaction) -> Result<(), Error> {
        let authorized_transaction = self.wallet.authorize(rand::rng(), tx)?;
        self.submit_transaction(authorized_transaction)
    }

    pub async fn get_new_main_address(
        &self,
    ) -> Result<bitcoin::Address<bitcoin::address::NetworkChecked>, Error> {
        let Some(miner) = self.miner.as_ref() else {
            return Err(Error::NoCusfMainchainWalletClient);
        };
        let mut miner_write = miner.write().await;
        let cusf_mainchain = &mut miner_write.cusf_mainchain;
        let mainchain_info = cusf_mainchain.get_chain_info().await?;
        let cusf_mainchain_wallet = &mut miner_write.cusf_mainchain_wallet;
        let res = cusf_mainchain_wallet
            .create_new_address()
            .await?
            .require_network(mainchain_info.network)
            .unwrap();
        drop(miner_write);
        Ok(res)
    }

    pub fn get_new_main_address_blocking(
        &self,
    ) -> Result<bitcoin::Address<bitcoin::address::NetworkChecked>, Error> {
        self.runtime.block_on(self.get_new_main_address())
    }

    const EMPTY_BLOCK_BMM_BRIBE: bitcoin::Amount =
        bitcoin::Amount::from_sat(1000);

    /// Assemble a block to blind merge mine, without requesting BMM for it
    async fn build_block_template(
        &self,
        fee: Option<bitcoin::Amount>,
    ) -> Result<BlockTemplate, Error> {
        let prev_main_hash = self
            .node
            .with_cusf_mainchain(|cusf_mainchain| cusf_mainchain.clone())
            .get_chain_tip()
            .await?
            .block_hash;
        let tip_hash = self.node.try_get_best_hash()?;
        // If `prev_side_hash` is not the best tip to mine on, then mine an
        // empty block.
        // This is a temporary fix, ideally we always choose the best tip to
        // mine on
        let prev_side_hash = if let Some(tip_hash) = tip_hash {
            let tip_header = self.node.get_header(tip_hash)?;
            let archive = self.node.archive();
            let prev_main_hash_header_in_archive = {
                let rotxn =
                    self.node.env().read_txn().map_err(node::Error::from)?;
                archive
                    .try_get_main_header_info(&rotxn, prev_main_hash.as_ref())
                    .map_err(node::Error::from)?
                    .is_some()
            };
            if !prev_main_hash_header_in_archive {
                // Request mainchain header info
                if !self
                    .node
                    .request_mainchain_ancestor_infos(prev_main_hash)
                    .await?
                {
                    return Err(Error::RequestMainchainAncestorInfos {
                        block_hash: prev_main_hash,
                    });
                }
            }
            let rotxn =
                self.node.env().read_txn().map_err(node::Error::from)?;
            let last_common_main_ancestor = archive
                .last_common_main_ancestor(
                    &rotxn,
                    prev_main_hash.get(),
                    tip_header.prev_main_hash,
                )
                .map_err(node::Error::from)?;
            if last_common_main_ancestor == tip_header.prev_main_hash {
                Some(tip_hash)
            } else {
                // Find a tip to mine on
                archive
                    .ancestor_headers(&rotxn, tip_hash)
                    .find_map(|(block_hash, header)| {
                        if header.prev_main_hash == last_common_main_ancestor {
                            Ok(None)
                        } else if archive.is_main_descendant(
                            &rotxn,
                            header.prev_main_hash,
                            last_common_main_ancestor,
                        )? {
                            Ok(Some(block_hash))
                        } else {
                            Ok(None)
                        }
                    })
                    .map_err(node::Error::from)?
            }
        } else {
            None
        };
        let (bribe, header, body, fees) = if prev_side_hash == tip_hash {
            const NUM_TRANSACTIONS: usize = 1000;
            let (txs, tx_fees) =
                self.node.get_transactions(NUM_TRANSACTIONS)?;
            let coinbase = {
                let outputs = match tx_fees {
                    bitcoin::Amount::ZERO => Vec::new(),
                    // A template is built on every poll and mostly thrown
                    // away, so it must not derive an address each time.
                    _ => vec![types::Output {
                        address: self.wallet.get_or_generate_last_address()?,
                        content: types::OutputContent::Value(tx_fees),
                    }],
                };
                Coinbase {
                    memo: Vec::new(),
                    outputs: outputs.into(),
                }
            };
            let mut authorizations = {
                let capacity =
                    txs.iter().map(|tx| tx.authorizations.len()).sum();
                Vec::with_capacity(capacity)
            };
            let mut filled_txs = Vec::with_capacity(txs.len());
            for tx in txs {
                let AuthorizedTransaction {
                    transaction,
                    authorizations: tx_authorizations,
                } = tx;
                authorizations.extend(tx_authorizations);
                filled_txs.push(transaction);
            }
            let merkle_root = types::Body::compute_merkle_root(
                &coinbase,
                &filled_txs,
                &authorizations,
            )?;
            let roots = self.compute_roots(
                prev_main_hash.get(),
                prev_side_hash,
                &coinbase,
                &mut filled_txs,
                merkle_root,
            )?;
            let transactions =
                filled_txs.into_iter().map(|tx| tx.transaction).collect();
            let body = types::Body {
                coinbase,
                transactions,
                authorizations,
            };
            let header = types::Header {
                merkle_root,
                roots,
                prev_side_hash,
                prev_main_hash: prev_main_hash.get(),
            };
            let bribe = fee.unwrap_or_else(|| {
                if tx_fees > bitcoin::Amount::ZERO {
                    tx_fees
                } else {
                    Self::EMPTY_BLOCK_BMM_BRIBE
                }
            });
            (bribe, header, body, tx_fees)
        } else {
            let coinbase = Default::default();
            let mut txs: Vec<FilledTransaction> = Vec::new();
            let merkle_root =
                types::Body::compute_merkle_root(&coinbase, &txs, &[])?;
            let roots = self.compute_roots(
                prev_main_hash.get(),
                prev_side_hash,
                &coinbase,
                &mut txs,
                merkle_root,
            )?;
            let body = types::Body::new(Vec::new(), coinbase);
            let header = types::Header {
                merkle_root,
                roots,
                prev_side_hash,
                prev_main_hash: prev_main_hash.get(),
            };
            let bribe = Self::EMPTY_BLOCK_BMM_BRIBE;
            (bribe, header, body, bitcoin::Amount::ZERO)
        };
        Ok(BlockTemplate {
            bribe,
            header,
            body,
            fees,
        })
    }

    /// Compute the header roots for a block template: the accumulator
    /// after 2WPD events, the block's transactions, and withdrawal
    /// bundle construction.
    fn compute_roots(
        &self,
        prev_main_hash: bitcoin::BlockHash,
        prev_side_hash: Option<types::BlockHash>,
        coinbase: &Coinbase,
        filled_txs: &mut [FilledTransaction],
        merkle_root: types::MerkleRoot,
    ) -> Result<Vec<types::UtreexoNodeHash>, Error> {
        let coinbase_txid = Coinbase::compute_txid(
            &merkle_root,
            &prev_main_hash,
            prev_side_hash.as_ref(),
        );
        let two_way_peg_data =
            self.node.get_pending_two_way_peg_data(prev_main_hash)?;
        let (next_height, drop_due, tip_accumulator) = {
            let rotxn =
                self.node.env().read_txn().map_err(node::Error::from)?;
            let next_height = if let Some(prev_side_hash) = prev_side_hash {
                self.node
                    .archive()
                    .get_height(&rotxn, prev_side_hash)
                    .map_err(node::Error::from)?
                    + 1
            } else {
                0
            };
            let drop_due = self
                .node
                .state()
                .stale_pending_bundle_drop_due(&rotxn, next_height)
                .map_err(node::Error::from)?;
            let tip_accumulator = if let Some(prev_side_hash) = prev_side_hash {
                self.node
                    .archive()
                    .get_accumulator(&rotxn, prev_side_hash)
                    .map_err(node::Error::from)?
            } else {
                types::Accumulator::default()
            };
            (next_height, drop_due, tip_accumulator)
        };
        if two_way_peg_data.block_info.is_empty() && !drop_due {
            // Fast path: no 2WPD events and no stale-bundle drop, so
            // the post-events accumulator is the tip accumulator, and
            // tx proofs remain valid.
            let mut accumulator = tip_accumulator;
            let () = types::Body::modify_memforest(
                coinbase_txid,
                coinbase.outputs.as_slice(),
                filled_txs,
                &mut accumulator.0,
            )?;
            let rotxn =
                self.node.env().read_txn().map_err(node::Error::from)?;
            let construction_diff = self
                .node
                .state()
                .simulate_withdrawal_bundle_construction(
                    &rotxn,
                    next_height,
                    filled_txs,
                    coinbase,
                    coinbase_txid,
                )
                .map_err(node::Error::from)?;
            let () = accumulator.apply_diff(construction_diff)?;
            return Ok(accumulator.get_roots());
        }
        // Slow path: dry-run the full application in a scratch write
        // txn that is then aborted.
        let mut rwtxn = self
            .node
            .env()
            .write_txn()
            .map_err(|err| node::Error::DbEnv(err.into()))?;
        self.node
            .state()
            .connect_two_way_peg_data(&mut rwtxn, &two_way_peg_data)
            .map_err(node::Error::from)?;
        let mut accumulator = self
            .node
            .state()
            .get_accumulator(&rwtxn)
            .map_err(node::Error::from)?;
        // tx proofs were made against the pre-events accumulator;
        // regenerate them
        let block_outputs: HashMap<OutPoint, Output> = filled_txs
            .iter()
            .flat_map(|tx| tx.transaction.outputs_by_outpoint())
            .collect();
        for tx in filled_txs.iter_mut() {
            self.node
                .state()
                .regenerate_proof(&rwtxn, &block_outputs, &mut tx.transaction)
                .map_err(node::Error::from)?;
        }
        let () = types::Body::modify_memforest(
            coinbase_txid,
            coinbase.outputs.as_slice(),
            filled_txs,
            &mut accumulator.0,
        )?;
        let construction_diff = self
            .node
            .state()
            .simulate_withdrawal_bundle_construction(
                &rwtxn,
                next_height,
                filled_txs,
                coinbase,
                coinbase_txid,
            )
            .map_err(node::Error::from)?;
        let () = accumulator.apply_diff(construction_diff)?;
        rwtxn.abort();
        Ok(accumulator.get_roots())
    }

    /// Assemble a block to blind merge mine. The caller requests BMM for
    /// `header.hash()` itself, and submits the block via `connect_block` once
    /// its BMM request is included in a mainchain block.
    pub async fn get_block_template(&self) -> Result<BlockTemplate, Error> {
        self.build_block_template(None).await
    }

    /// Connect a block for which a BMM request was included in the specified
    /// mainchain block. Returns `true` if it was accepted as the new tip.
    pub async fn connect_block(
        &self,
        block: types::Block,
        main_block_hash: bitcoin::BlockHash,
    ) -> Result<bool, Error> {
        let types::Block { header, body } = block;
        let accepted = self
            .node
            .submit_block(main_block_hash, &header, &body)
            .await?;
        if accepted {
            let () = self.update()?;
        }
        Ok(accepted)
    }

    /// Attempt to mine a sidechain block
    pub async fn mine(
        &self,
        fee: Option<bitcoin::Amount>,
    ) -> Result<(), Error> {
        let Some(miner) = self.miner.as_ref() else {
            return Err(Error::NoCusfMainchainWalletClient);
        };
        let BlockTemplate {
            bribe,
            header,
            body,
            ..
        } = self.build_block_template(fee).await?;
        let mut miner_write = miner.write().await;
        let bmm_txid = miner_write
            .attempt_bmm(bribe.to_sat(), 0, header, body)
            .await?;

        tracing::debug!(%bmm_txid, "mine: confirming BMM...");
        if let Some((main_hash, header, body)) =
            miner_write.confirm_bmm().await.inspect_err(|err| {
                tracing::error!("{:#}", coinshift::util::ErrorChain::new(err))
            })?
        {
            tracing::debug!(
                %main_hash, side_hash = %header.hash(), "mine: confirmed BMM, submitting block",
            );
            match self
                .node
                .submit_block(main_hash, &header, &body)
                .await
                .inspect_err(|err| {
                    tracing::error!(
                        "{:#}",
                        coinshift::util::ErrorChain::new(err)
                    )
                })? {
                true => {
                    tracing::debug!(
                         %main_hash, "mine: BMM accepted as new tip",
                    );
                }
                false => {
                    tracing::warn!(
                        %main_hash, "mine: BMM not accepted as new tip",
                    );
                }
            }
        }

        drop(miner_write);
        let () = self.update()?;

        self.node
            .regenerate_proof(&mut self.transaction.write())
            .inspect_err(|err| {
                tracing::error!("mine: unable to regenerate proof: {err:#}");
            })?;
        Ok(())
    }

    pub async fn deposit(
        &self,
        address: Address,
        amount: bitcoin::Amount,
        fee: bitcoin::Amount,
    ) -> Result<bitcoin::Txid, Error> {
        let Some(miner) = self.miner.as_ref() else {
            return Err(Error::NoCusfMainchainWalletClient);
        };
        let mut miner_write = miner.write().await;
        let txid = miner_write
            .cusf_mainchain_wallet
            .create_deposit_tx(address, amount.to_sat(), fee.to_sat())
            .await?;
        drop(miner_write);
        Ok(txid)
    }

    pub fn deposit_blocking(
        &self,
        address: Address,
        amount: bitcoin::Amount,
        fee: bitcoin::Amount,
    ) -> Result<bitcoin::Txid, Error> {
        self.runtime.block_on(self.deposit(address, amount, fee))
    }
}

impl Drop for App {
    // If only one reference exists (ie. within self), abort the wallet update
    // task. A dropped clone must not stop the task the other clones use.
    fn drop(&mut self) {
        // use `Arc::get_mut` since `Arc::into_inner` requires ownership of the
        // Arc, and cloning would increase the reference count
        if let Some(task) = Arc::get_mut(&mut self.task) {
            task.abort()
        }
        if let Some(swap_task) = Arc::get_mut(&mut self.swap_task) {
            swap_task.abort()
        }
    }
}
