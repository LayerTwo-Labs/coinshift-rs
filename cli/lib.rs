use std::{
    collections::HashMap,
    marker::PhantomData,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use http::HeaderMap;
use jsonrpsee::{core::client::ClientT, http_client::HttpClientBuilder};

use coinshift::parent_chain_rpc::RpcConfig;
use coinshift_app_rpc_api::{
    coinshift::RpcClient as _,
    logger::{RedactingLoggerLayer, is_loggable},
    node::{PrivateRpcClient as _, RpcClient as _, get_block::RpcClient as _},
    typewit::const_marker::Bool,
    wallet::RpcClient as _,
};
use coinshift_types::{
    Address, M6id, ParentChainType, SwapId, Txid, net::PeerAddress,
    wallet::TransferDests,
};
use tracing_subscriber::{filter::filter_fn, layer::SubscriberExt as _};

fn l1_config_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("coinshift")
        .join("l1_rpc_configs.json")
}

/// Files that hold the wallet secrets. A secret in an argument would show in
/// the process list and in the shell history.
#[derive(clap::Args, Clone, Debug)]
pub struct SeedArgs {
    /// File that holds the mnemonic seed phrase
    #[arg(long)]
    mnemonic_file: PathBuf,
    /// File that holds the BIP39 passphrase on one line. Omit it if the
    /// wallet has no passphrase.
    #[arg(long)]
    passphrase_file: Option<PathBuf>,
}

impl SeedArgs {
    /// Returns the mnemonic and the passphrase
    fn read(&self) -> anyhow::Result<(String, Option<String>)> {
        let read = |path: &Path| {
            std::fs::read_to_string(path)
                .with_context(|| format!("failed to read `{}`", path.display()))
        };
        let mnemonic = read(&self.mnemonic_file)?.trim().to_owned();
        let passphrase = match &self.passphrase_file {
            Some(path) => {
                // A passphrase can start or end with a space
                let passphrase = read(path)?;
                Some(passphrase.trim_end_matches(['\r', '\n']).to_owned())
            }
            None => None,
        };
        Ok((mnemonic, passphrase))
    }
}

fn read_l1_configs() -> anyhow::Result<HashMap<ParentChainType, RpcConfig>> {
    let path = l1_config_path();
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let s = std::fs::read_to_string(&path).map_err(|err| {
        anyhow::anyhow!("read config: {}: {err}", path.display())
    })?;
    Ok(serde_json::from_str(&s)?)
}

fn parse_swap_id(s: &str) -> anyhow::Result<SwapId> {
    let bytes = const_hex::decode(s)
        .map_err(|err| anyhow::anyhow!("invalid swap_id hex: {err}"))?;
    let arr: [u8; 32] = bytes.try_into().map_err(|_| {
        anyhow::anyhow!("swap_id must be 32 bytes (64 hex chars)")
    })?;
    Ok(SwapId(arr))
}

fn parse_parent_chain(s: &str) -> anyhow::Result<ParentChainType> {
    match s.to_lowercase().as_str() {
        "btc" => Ok(ParentChainType::BTC),
        "bch" => Ok(ParentChainType::BCH),
        "ltc" => Ok(ParentChainType::LTC),
        "signet" => Ok(ParentChainType::Signet),
        "regtest" => Ok(ParentChainType::Regtest),
        _ => Err(anyhow::anyhow!(
            "unknown parent_chain '{s}', use: btc, bch, ltc, signet, regtest"
        )),
    }
}

struct JsonParser<T>(PhantomData<T>);

impl<T> JsonParser<T> {
    fn parse(
        s: &str,
    ) -> Result<T, serde_path_to_error::Error<serde_json::Error>>
    where
        T: serde::de::DeserializeOwned,
    {
        let mut deserializer = serde_json::Deserializer::from_str(s);
        serde_path_to_error::deserialize(&mut deserializer)
    }
}

#[derive(Clone, Debug, Subcommand)]
#[command(arg_required_else_help(true))]
pub enum Command {
    /// Get balance in sats
    Balance,
    /// Connect a block for which a BMM request was included in the specified
    /// mainchain block. The block is the JSON returned by `get-block-template`.
    ConnectBlock {
        block: String,
        main_block_hash: bitcoin::BlockHash,
    },
    /// Connect to a peer
    ConnectPeer { addr: PeerAddress },
    /// Deposit to address
    CreateDeposit {
        address: Address,
        #[arg(long)]
        value_sats: u64,
        #[arg(long)]
        fee_sats: u64,
    },
    /// Create a tx that transfers funds to the specified address
    CreateTransfer {
        dest: Address,
        #[arg(long)]
        value_sats: u64,
        #[arg(long)]
        fee_sats: u64,
    },
    /// Create a tx that transfers funds to each address in a JSON map of
    /// address to value in sats, such as `{"<address>": 1000}`
    CreateTransferMany {
        #[arg(value_parser = JsonParser::<TransferDests>::parse)]
        dests: TransferDests,
        #[arg(long)]
        fee_sats: u64,
    },
    /// Creates a tx that initiates a withdrawal to the specified mainchain
    /// address
    CreateWithdrawal {
        mainchain_address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
        #[arg(long)]
        amount_sats: u64,
        #[arg(long)]
        fee_sats: u64,
        #[arg(long)]
        mainchain_fee_sats: u64,
    },
    /// Format a deposit address
    FormatDepositAddress { address: Address },
    /// Delete peer from known_peers DB.
    /// Connections to the peer are not terminated.
    ForgetPeer { addr: PeerAddress },
    /// Generate a mnemonic seed phrase
    GenerateMnemonic,
    /// Get the best mainchain block hash
    GetBestMainchainBlockHash,
    /// Get the best sidechain block hash
    GetBestSidechainBlockHash,
    /// Get the block with specified block hash, if it exists
    GetBlock {
        block_hash: coinshift_types::BlockHash,
        verbose: Option<bool>,
    },
    /// Get the current block count
    GetBlockcount,
    /// Get the block hash at the specified height in the active chain, if it
    /// exists
    GetBlockHash { height: u32 },
    /// Get the transaction facts of a block in the active chain, with the
    /// outputs that the block created or spent outside its body
    GetBlockIndex {
        block_hash: coinshift_types::BlockHash,
    },
    /// Assemble a block to blind merge mine, without requesting BMM for it
    GetBlockTemplate,
    /// Get mainchain blocks that commit to a specified block hash
    GetBmmInclusions {
        block_hash: coinshift_types::BlockHash,
    },
    /// Get a new address
    GetNewAddress,
    /// Get stxos for addresses
    GetStxos {
        #[arg(required = true)]
        addresses: Vec<Address>,
    },
    /// Get transaction by txid
    GetTransaction { txid: Txid },
    /// Get utxos for addresses
    GetUtxos {
        #[arg(required = true)]
        addresses: Vec<Address>,
    },
    /// Get the issued wallet addresses, sorted by base58 encoding
    GetWalletAddresses,
    /// Get wallet UTXOs
    GetWalletUtxos,
    /// Get the unconfirmed wallet UTXOs that the wallet may spend
    GetUnconfirmedWalletUtxos,
    /// Get withdrawal bundle by M6id
    GetWithdrawalBundle { m6id: M6id },
    /// Invalidate a block, potentially re-orging to a valid ancestor of the
    /// current tip.
    InvalidateBlock {
        block_hash: coinshift_types::BlockHash,
    },
    /// Get the height of the latest failed withdrawal bundle
    LatestFailedWithdrawalBundleHeight,
    /// List peers
    ListPeers,
    /// List the transactions that the mempool holds
    ListMempool,
    /// List all UTXOs
    ListUtxos,
    /// Attempt to mine a sidechain block
    Mine {
        #[arg(long)]
        fee_sats: Option<u64>,
    },
    /// Get pending withdrawal bundle
    PendingWithdrawalBundle,
    /// Show OpenAPI schema
    #[command(name = "openapi-schema")]
    OpenApiSchema,
    /// Remove a tx from the mempool
    RemoveFromMempool { txid: Txid },
    /// Set the wallet seed from a mnemonic seed phrase
    SetSeedFromMnemonic {
        #[command(flatten)]
        seed: SeedArgs,
    },
    /// Get total sidechain wealth
    SidechainWealth,
    /// Sign a transaction, and optionally broadcast it.
    SignTransaction {
        #[arg(value_parser = JsonParser::<coinshift_types::Transaction>::parse)]
        transaction: coinshift_types::Transaction,
        #[arg(default_value_t = false)]
        broadcast: bool,
    },
    /// Verify and broadcast a transaction
    SubmitTransaction {
        #[arg(
            value_parser =
                JsonParser::<coinshift_types::AuthorizedTransaction>::parse
        )]
        transaction: coinshift_types::AuthorizedTransaction,
    },
    /// Stop the node
    Stop,
    /// Accept an open swap for your L2 address, on chain.
    ///
    /// Do this BEFORE the L1 payment: the reservation keeps a second claimer
    /// from an L1 payment for the same swap.
    AcceptSwap {
        #[arg(long, value_parser = parse_swap_id)]
        swap_id: SwapId,
        /// Defaults to an address of this wallet
        #[arg(long)]
        l2_claimer_address: Option<Address>,
        #[arg(long)]
        fee_sats: Option<u64>,
    },
    /// Cancel an open swap that nobody reserved, on chain. The escrow, less
    /// the fee, goes back to this wallet.
    CancelSwap {
        /// Swap ID (64 hex chars)
        #[arg(value_parser = parse_swap_id)]
        swap_id: SwapId,
        #[arg(long)]
        fee_sats: Option<u64>,
    },
    /// Claim a swap after its L1 transaction has the required confirmations.
    /// The escrow goes to the L2 address that the L1 transaction commits to.
    ClaimSwap {
        #[arg(long, value_parser = parse_swap_id)]
        swap_id: SwapId,
        #[arg(long)]
        l2_claimer_address: Option<Address>,
        /// Hex-encoded L1 payment proof. By default, the configured L1 node
        /// gives the proof.
        #[arg(long)]
        l1_proof: Option<String>,
    },
    /// Create an L2 to L1 swap. With no l2_recipient, anyone can fill it.
    CreateSwap {
        #[arg(long, value_parser = parse_parent_chain)]
        parent_chain: ParentChainType,
        #[arg(long)]
        l1_recipient_address: String,
        #[arg(long)]
        l1_amount_sats: u64,
        #[arg(long)]
        l2_recipient: Option<Address>,
        #[arg(long)]
        l2_amount_sats: u64,
        #[arg(long)]
        required_confirmations: Option<u32>,
        #[arg(long)]
        fee_sats: u64,
    },
    /// Show the L1 RPC config of all chains, or of one chain
    GetL1Config {
        #[arg(long, value_parser = parse_parent_chain)]
        chain: Option<ParentChainType>,
    },
    /// Get the status of a swap
    GetSwapStatus {
        #[arg(long, value_parser = parse_swap_id)]
        swap_id: SwapId,
    },
    /// Show the hex-encoded data of the OP_RETURN output that the L1 payment of
    /// a swap must have. A payment without this output cannot claim the swap.
    L1PaymentCommitment {
        #[arg(long, value_parser = parse_swap_id)]
        swap_id: SwapId,
        #[arg(long)]
        l2_claimer_address: Address,
    },
    /// List all swaps
    ListSwaps,
    /// List swaps for a recipient address
    ListSwapsByRecipient { recipient: Address },
    /// Get the progress of the startup sync with the mainchain
    MainchainSyncProgress,
    /// Rebuild all swaps from the blockchain
    ReconstructSwaps,
    /// Set the wallet seed from a mnemonic, then show addresses and balance
    RecoverFromMnemonic {
        #[command(flatten)]
        seed: SeedArgs,
    },
    /// Set the L1 RPC config for a parent chain
    SetL1Config {
        #[arg(long, value_parser = parse_parent_chain)]
        parent_chain: ParentChainType,
        #[arg(long)]
        url: String,
        #[arg(long, default_value = "")]
        user: String,
        #[arg(long, default_value = "")]
        password: String,
    },
    /// Set the L1 txid and confirmations of a swap. claim-swap gets the L1
    /// payment proof for this txid.
    UpdateSwapL1Txid {
        #[arg(long, value_parser = parse_swap_id)]
        swap_id: SwapId,
        #[arg(long)]
        l1_txid_hex: String,
        #[arg(long)]
        confirmations: u32,
        #[arg(long)]
        l2_claimer_address: Option<Address>,
    },
}

#[derive(Clone, Debug, Parser)]
#[command(author, version, about, long_about = None)]
pub struct Cli {
    /// Base URL used for requests to the RPC server.
    #[arg(default_value = "http://localhost:6015", long)]
    pub rpc_url: url::Url,

    /// Bearer token for guarded RPC methods. Overrides `--rpc-cookie-file`.
    #[arg(long, env = "COINSHIFT_RPC_AUTH_TOKEN")]
    pub rpc_auth_token: Option<String>,

    /// Node RPC cookie file. Defaults to `<data dir>/coinshift/.cookie`.
    #[arg(long)]
    pub rpc_cookie_file: Option<PathBuf>,

    #[arg(long, help = "Timeout for RPC requests in seconds (default: 60)")]
    pub timeout: Option<u64>,

    #[arg(short, long, help = "Enable verbose HTTP output")]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Command,
}
/// Handle a command, returning CLI output
async fn handle_command<RpcClient>(
    rpc_client: &RpcClient,
    command: Command,
) -> anyhow::Result<String>
where
    RpcClient: ClientT + Sync,
{
    Ok(match command {
        Command::Balance => {
            let balance = rpc_client.balance().await?;
            serde_json::to_string_pretty(&balance)?
        }
        Command::ConnectBlock {
            block,
            main_block_hash,
        } => {
            let block = serde_json::from_str(&block)?;
            let accepted =
                rpc_client.connect_block(block, main_block_hash).await?;
            format!("{accepted}")
        }
        Command::GetBlockHash { height } => {
            let block_hash = rpc_client.get_block_hash(height).await?;
            serde_json::to_string_pretty(&block_hash)?
        }
        Command::GetBlockIndex { block_hash } => {
            let block_index = rpc_client.get_block_index(block_hash).await?;
            serde_json::to_string_pretty(&block_index)?
        }
        Command::ConnectPeer { addr } => {
            let () = rpc_client.connect_peer(addr).await?;
            String::default()
        }
        Command::CreateDeposit {
            address,
            value_sats,
            fee_sats,
        } => {
            let txid = rpc_client
                .create_deposit(address, value_sats, fee_sats)
                .await?;
            format!("{txid}")
        }
        Command::CreateTransfer {
            dest,
            value_sats,
            fee_sats,
        } => {
            let txid = rpc_client
                .create_transfer(dest, value_sats, fee_sats)
                .await?;
            format!("{txid}")
        }
        Command::CreateTransferMany { dests, fee_sats } => {
            let txid = rpc_client.create_transfer_many(dests, fee_sats).await?;
            format!("{txid}")
        }
        Command::CreateWithdrawal {
            mainchain_address,
            amount_sats,
            fee_sats,
            mainchain_fee_sats,
        } => {
            let txid = rpc_client
                .create_withdrawal(
                    mainchain_address,
                    amount_sats,
                    fee_sats,
                    mainchain_fee_sats,
                )
                .await?;
            format!("{txid}")
        }
        Command::FormatDepositAddress { address } => {
            rpc_client.format_deposit_address(address).await?
        }
        Command::ForgetPeer { addr } => {
            rpc_client.forget_peer(addr).await?;
            String::default()
        }
        Command::GetBestMainchainBlockHash => {
            let block_hash = rpc_client.get_best_mainchain_block_hash().await?;
            serde_json::to_string_pretty(&block_hash)?
        }
        Command::GetBestSidechainBlockHash => {
            let block_hash = rpc_client.get_best_sidechain_block_hash().await?;
            serde_json::to_string_pretty(&block_hash)?
        }
        Command::GetBlock {
            block_hash,
            verbose,
        } => match verbose {
            Some(true) => {
                let block =
                    rpc_client.get_block(block_hash, Bool::<true>).await?;
                serde_json::to_string_pretty(&block)?
            }
            Some(false) | None => {
                let block =
                    rpc_client.get_block(block_hash, Bool::<false>).await?;
                serde_json::to_string_pretty(&block)?
            }
        },
        Command::GetBlockcount => {
            let blockcount = rpc_client.getblockcount().await?;
            format!("{blockcount}")
        }
        Command::GetBlockTemplate => {
            let template = rpc_client.get_block_template().await?;
            serde_json::to_string_pretty(&template)?
        }
        Command::GetBmmInclusions { block_hash } => {
            let bmm_inclusions =
                rpc_client.get_bmm_inclusions(block_hash).await?;
            serde_json::to_string_pretty(&bmm_inclusions)?
        }
        Command::GenerateMnemonic => rpc_client.generate_mnemonic().await?,
        Command::GetNewAddress => {
            let address = rpc_client.get_new_address().await?;
            format!("{address}")
        }
        Command::GetStxos { addresses } => {
            let addresses = addresses.into_iter().collect();
            let stxos = rpc_client.get_stxos(addresses).await?;
            serde_json::to_string_pretty(&stxos)?
        }
        Command::GetTransaction { txid } => {
            let tx_info = rpc_client.get_transaction(txid).await?;
            serde_json::to_string_pretty(&tx_info)?
        }
        Command::GetUtxos { addresses } => {
            let addresses = addresses.into_iter().collect();
            let utxos = rpc_client.get_utxos(addresses).await?;
            serde_json::to_string_pretty(&utxos)?
        }
        Command::GetWalletAddresses => {
            let addresses = rpc_client.get_wallet_addresses().await?;
            serde_json::to_string_pretty(&addresses)?
        }
        Command::GetWalletUtxos => {
            let utxos = rpc_client.get_wallet_utxos().await?;
            serde_json::to_string_pretty(&utxos)?
        }
        Command::GetUnconfirmedWalletUtxos => {
            let utxos = rpc_client.get_unconfirmed_wallet_utxos().await?;
            serde_json::to_string_pretty(&utxos)?
        }
        Command::GetWithdrawalBundle { m6id } => {
            let withdrawal_bundle =
                rpc_client.get_withdrawal_bundle(m6id).await?;
            serde_json::to_string_pretty(&withdrawal_bundle)?
        }
        Command::InvalidateBlock { block_hash } => {
            let () = rpc_client.invalidate_block(block_hash).await?;
            String::default()
        }
        Command::LatestFailedWithdrawalBundleHeight => {
            let height =
                rpc_client.latest_failed_withdrawal_bundle_height().await?;
            serde_json::to_string_pretty(&height)?
        }
        Command::ListPeers => {
            let peers = rpc_client.list_peers().await?;
            serde_json::to_string_pretty(&peers)?
        }
        Command::ListMempool => {
            let txs = rpc_client.list_mempool().await?;
            serde_json::to_string_pretty(&txs)?
        }
        Command::ListUtxos => {
            let utxos = rpc_client.list_utxos().await?;
            serde_json::to_string_pretty(&utxos)?
        }
        Command::Mine { fee_sats } => {
            let () = rpc_client.mine(fee_sats).await?;
            String::default()
        }
        Command::PendingWithdrawalBundle => {
            let withdrawal_bundle =
                rpc_client.pending_withdrawal_bundle().await?;
            serde_json::to_string_pretty(&withdrawal_bundle)?
        }
        Command::OpenApiSchema => {
            use utoipa::OpenApi as _;
            let mut schema = coinshift_app_rpc_api::open_api::RpcDoc::openapi();
            schema.merge(coinshift_app_rpc_api::node::PrivateRpcDoc::openapi());
            schema.merge(coinshift_app_rpc_api::node::RpcDoc::openapi());
            schema.merge(coinshift_app_rpc_api::wallet::RpcDoc::openapi());
            schema.merge(coinshift_app_rpc_api::coinshift::RpcDoc::openapi());
            schema.to_pretty_json()?
        }
        Command::RemoveFromMempool { txid } => {
            let () = rpc_client.remove_from_mempool(txid).await?;
            String::default()
        }
        Command::SetSeedFromMnemonic { seed } => {
            let (mnemonic, passphrase) = seed.read()?;
            let () = rpc_client
                .set_seed_from_mnemonic(mnemonic, passphrase)
                .await?;
            String::default()
        }
        Command::SidechainWealth => {
            let sidechain_wealth = rpc_client.sidechain_wealth_sats().await?;
            format!("{sidechain_wealth}")
        }
        Command::SignTransaction {
            transaction,
            broadcast,
        } => {
            let authorized = rpc_client
                .sign_transaction(transaction, Some(broadcast))
                .await?;
            serde_json::to_string_pretty(&authorized)?
        }
        Command::SubmitTransaction { transaction } => {
            let txid = rpc_client.submit_transaction(transaction).await?;
            format!("{txid}")
        }
        Command::Stop => {
            let () = rpc_client.stop().await?;
            String::default()
        }
        Command::AcceptSwap {
            swap_id,
            l2_claimer_address,
            fee_sats,
        } => {
            let txid = rpc_client
                .accept_swap(swap_id, l2_claimer_address, fee_sats)
                .await?;
            format!("Swap reserved: txid={txid}")
        }
        Command::CancelSwap { swap_id, fee_sats } => {
            let txid = rpc_client.cancel_swap(swap_id, fee_sats).await?;
            format!("Swap cancelled: txid={txid}")
        }
        Command::ClaimSwap {
            swap_id,
            l2_claimer_address,
            l1_proof,
        } => {
            let txid = rpc_client
                .claim_swap(swap_id, l2_claimer_address, l1_proof)
                .await?;
            format!("Swap claimed: txid={txid}")
        }
        Command::CreateSwap {
            parent_chain,
            l1_recipient_address,
            l1_amount_sats,
            l2_recipient,
            l2_amount_sats,
            required_confirmations,
            fee_sats,
        } => {
            let (swap_id, txid) = rpc_client
                .create_swap(
                    parent_chain,
                    l1_recipient_address,
                    l1_amount_sats,
                    l2_recipient,
                    l2_amount_sats,
                    required_confirmations,
                    fee_sats,
                )
                .await?;
            format!("Swap created: id={swap_id} txid={txid}")
        }
        Command::GetL1Config { chain } => {
            let configs: HashMap<_, _> = read_l1_configs()?
                .into_iter()
                .filter(|(parent_chain, _)| {
                    chain.is_none_or(|chain| chain == *parent_chain)
                })
                .collect();
            serde_json::to_string_pretty(&configs)?
        }
        Command::GetSwapStatus { swap_id } => {
            let status = rpc_client.get_swap_status(swap_id).await?;
            serde_json::to_string_pretty(&status)?
        }
        Command::L1PaymentCommitment {
            swap_id,
            l2_claimer_address,
        } => {
            rpc_client
                .l1_payment_commitment(swap_id, l2_claimer_address)
                .await?
        }
        Command::ListSwaps => {
            let swaps = rpc_client.list_swaps().await?;
            serde_json::to_string_pretty(&swaps)?
        }
        Command::ListSwapsByRecipient { recipient } => {
            let swaps = rpc_client.list_swaps_by_recipient(recipient).await?;
            serde_json::to_string_pretty(&swaps)?
        }
        Command::MainchainSyncProgress => {
            let progress = rpc_client.mainchain_sync_progress().await?;
            serde_json::to_string_pretty(&progress)?
        }
        Command::ReconstructSwaps => {
            let count = rpc_client.reconstruct_swaps().await?;
            format!("Reconstructed {count} swaps from blockchain")
        }
        Command::RecoverFromMnemonic { seed } => {
            let (mnemonic, passphrase) = seed.read()?;
            let () = rpc_client
                .set_seed_from_mnemonic(mnemonic, passphrase)
                .await?;
            let addresses = rpc_client.get_wallet_addresses().await?;
            let balance = rpc_client.balance().await?;
            format!(
                "Recovery complete.\nAddresses:\n{}\nBalance: total {} sats, available {} sats",
                serde_json::to_string_pretty(&addresses)?,
                balance.total.to_sat(),
                balance.available.to_sat()
            )
        }
        Command::SetL1Config {
            parent_chain,
            url,
            user,
            password,
        } => {
            let path = l1_config_path();
            let mut configs = read_l1_configs()?;
            configs.insert(
                parent_chain,
                RpcConfig {
                    url,
                    user,
                    password,
                },
            );
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, serde_json::to_string_pretty(&configs)?)
                .map_err(|err| {
                    anyhow::anyhow!("write config: {}: {err}", path.display())
                })?;
            format!(
                "L1 RPC config saved for {} at {}",
                parent_chain.coin_name(),
                path.display()
            )
        }
        Command::UpdateSwapL1Txid {
            swap_id,
            l1_txid_hex,
            confirmations,
            l2_claimer_address,
        } => {
            let () = rpc_client
                .update_swap_l1_txid(
                    swap_id,
                    l1_txid_hex,
                    confirmations,
                    l2_claimer_address,
                )
                .await?;
            "Swap L1 txid updated".to_owned()
        }
    })
}

fn set_tracing_subscriber() -> anyhow::Result<()> {
    let stdout_layer = tracing_subscriber::fmt::layer()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .with_file(true)
        .with_line_number(true);

    let subscriber = tracing_subscriber::registry()
        .with(filter_fn(is_loggable))
        .with(stdout_layer);
    tracing::subscriber::set_global_default(subscriber)?;
    Ok(())
}

impl Cli {
    /// A missing cookie file gives no token, so public methods still work.
    fn rpc_auth_token(&self) -> anyhow::Result<Option<String>> {
        if let Some(token) = &self.rpc_auth_token {
            return Ok(Some(token.clone()));
        }
        let cookie_path = match &self.rpc_cookie_file {
            Some(cookie_path) => cookie_path.clone(),
            None => match dirs::data_dir() {
                Some(data_dir) => data_dir.join("coinshift").join(".cookie"),
                None => return Ok(None),
            },
        };
        match std::fs::read_to_string(&cookie_path) {
            Ok(content) => Ok(Some(content.trim().to_owned())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(anyhow::Error::new(err).context(format!(
                "failed to read RPC cookie file `{}`",
                cookie_path.display()
            ))),
        }
    }

    pub async fn run(self) -> anyhow::Result<String> {
        if self.verbose {
            set_tracing_subscriber()?;
        }

        const DEFAULT_TIMEOUT: u64 = 60;

        let request_id = uuid::Uuid::new_v4().as_simple().to_string();

        tracing::info!("request ID: {}", request_id);

        let mut headers = HeaderMap::from_iter([(
            http::header::HeaderName::from_static("x-request-id"),
            http::header::HeaderValue::from_str(&request_id)?,
        )]);
        if let Some(token) = self.rpc_auth_token()? {
            headers.insert(
                http::header::AUTHORIZATION,
                http::header::HeaderValue::from_str(&format!(
                    "Bearer {token}"
                ))?,
            );
        }

        let builder = HttpClientBuilder::default()
            .request_timeout(Duration::from_secs(
                self.timeout.unwrap_or(DEFAULT_TIMEOUT),
            ))
            .set_rpc_middleware(
                jsonrpsee::core::middleware::RpcServiceBuilder::new()
                    .layer(RedactingLoggerLayer::new(1024)),
            )
            .set_headers(headers);

        let client = builder.build(self.rpc_url)?;
        let result = handle_command(&client, self.command).await?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn parse_transfer_many() {
        let address = Address([1u8; 20]);
        let cli = Cli::parse_from([
            "coinshift_app_cli",
            "create-transfer-many",
            &format!("{{\"{address}\": 1000}}"),
            "--fee-sats",
            "500",
        ]);
        let Command::CreateTransferMany { dests, fee_sats } = cli.command
        else {
            panic!("expected create-transfer-many");
        };
        assert_eq!(dests.0, BTreeMap::from([(address, 1000)]));
        assert_eq!(fee_sats, 500);
    }

    // A repeated address must not silently drop one of the two payments.
    #[test]
    fn refuse_a_repeated_address() {
        let address = Address([1u8; 20]);
        let result = Cli::try_parse_from([
            "coinshift_app_cli",
            "create-transfer-many",
            &format!("{{\"{address}\": 1000, \"{address}\": 5000}}"),
            "--fee-sats",
            "500",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn seed_comes_from_files() -> anyhow::Result<()> {
        let dir = temp_dir::TempDir::new()?;
        let mnemonic_file = dir.child("mnemonic");
        let passphrase_file = dir.child("passphrase");
        std::fs::write(&mnemonic_file, "abandon ability able\n")?;
        std::fs::write(&passphrase_file, " two words \r\n")?;
        let cli = Cli::try_parse_from([
            "coinshift_app_cli".as_ref(),
            "set-seed-from-mnemonic".as_ref(),
            "--mnemonic-file".as_ref(),
            mnemonic_file.as_os_str(),
            "--passphrase-file".as_ref(),
            passphrase_file.as_os_str(),
        ])?;
        let Command::SetSeedFromMnemonic { seed } = cli.command else {
            anyhow::bail!("expected set-seed-from-mnemonic");
        };
        assert_eq!(
            seed.read()?,
            (
                "abandon ability able".to_owned(),
                Some(" two words ".to_owned())
            )
        );
        Ok(())
    }
}
