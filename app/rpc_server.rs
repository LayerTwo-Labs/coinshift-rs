use std::{collections::HashSet, net::SocketAddr, path::PathBuf};

use bitcoin::Amount;
use coinshift::{
    state,
    types::{
        Address, Block, BlockIndex, BlockIndexTx, M6id, MainchainSyncProgress,
        MempoolTx, ParentChainType, PointedOutput, SpentOutput, Swap, SwapId,
        SwapReservation, SwapTxId, Txid, WithdrawalBundle,
        net::{Peer, PeerAddress},
        wallet::{Balance, TransferDests},
    },
};
use coinshift_app_rpc_api::{
    self as rpc_api, logger::RedactingLoggerLayer, typewit::const_marker::Bool,
};
use jsonrpsee::{
    PendingSubscriptionSink, SubscriptionMessage,
    core::{
        RpcResult, SubscriptionResult, async_trait,
        middleware::RpcServiceBuilder,
    },
    server::{Server, middleware::http::HostFilterLayer},
    types::ErrorObject,
};
use tokio::sync::broadcast::error::RecvError;
use tower_http::{
    cors::CorsLayer,
    request_id::{
        MakeRequestId, PropagateRequestIdLayer, RequestId, SetRequestIdLayer,
    },
    trace::{DefaultOnFailure, DefaultOnResponse, TraceLayer},
};

use crate::{app::App, rpc_auth};

fn custom_err_msg(err_msg: impl Into<String>) -> ErrorObject<'static> {
    ErrorObject::owned(-1, err_msg.into(), Option::<()>::None)
}

fn custom_err<Error>(error: Error) -> ErrorObject<'static>
where
    anyhow::Error: From<Error>,
{
    let error = anyhow::Error::from(error);
    custom_err_msg(format!("{error:#}"))
}

#[derive(Clone)]
#[repr(transparent)]
pub struct RpcServerImpl<const ENABLE_PRIVATE_API: bool> {
    app: App,
}

pub struct PrivateOnlyRpcServerImpl;

#[async_trait]
impl rpc_api::open_api::RpcServer for PrivateOnlyRpcServerImpl {
    async fn openapi_schema(&self) -> RpcResult<utoipa::openapi::OpenApi> {
        use utoipa::OpenApi as _;
        let mut res = rpc_api::open_api::RpcDoc::openapi();
        res.merge(rpc_api::node::PrivateRpcDoc::openapi());
        res.merge(rpc_api::wallet::RpcDoc::openapi());
        res.merge(rpc_api::coinshift::RpcDoc::openapi());
        Ok(res)
    }
}

#[async_trait]
impl rpc_api::open_api::RpcServer for RpcServerImpl<false> {
    async fn openapi_schema(&self) -> RpcResult<utoipa::openapi::OpenApi> {
        use utoipa::OpenApi as _;
        let mut res = rpc_api::open_api::RpcDoc::openapi();
        res.merge(rpc_api::node::RpcDoc::openapi());
        Ok(res)
    }
}

#[async_trait]
impl rpc_api::open_api::RpcServer for RpcServerImpl<true> {
    async fn openapi_schema(&self) -> RpcResult<utoipa::openapi::OpenApi> {
        use utoipa::OpenApi as _;
        let mut res = rpc_api::open_api::RpcDoc::openapi();
        res.merge(rpc_api::node::PrivateRpcDoc::openapi());
        res.merge(rpc_api::node::RpcDoc::openapi());
        res.merge(rpc_api::wallet::RpcDoc::openapi());
        res.merge(rpc_api::coinshift::RpcDoc::openapi());
        Ok(res)
    }
}

#[async_trait]
impl rpc_api::node::PrivateRpcServer for RpcServerImpl<true> {
    async fn connect_peer(&self, addr: PeerAddress) -> RpcResult<()> {
        let resolved_addr = coinshift::net::resolve_peer_address(
            self.app.node.dns_resolver(),
            addr,
        )
        .await
        .map_err(custom_err)?;
        self.app
            .node
            .connect_peer(resolved_addr)
            .map_err(custom_err)
    }

    async fn forget_peer(&self, addr: PeerAddress) -> RpcResult<()> {
        match self.app.node.forget_peer(&addr) {
            Ok(_) => Ok(()),
            Err(err) => Err(custom_err(err)),
        }
    }

    async fn invalidate_block(
        &self,
        block_hash: coinshift::types::BlockHash,
    ) -> RpcResult<()> {
        self.app
            .node
            .invalidate_block(block_hash)
            .map_err(custom_err)
    }

    async fn remove_from_mempool(&self, txid: Txid) -> RpcResult<()> {
        self.app.node.remove_from_mempool(txid).map_err(custom_err)
    }

    async fn stop(&self) {
        std::process::exit(0);
    }
}

#[async_trait]
impl<const ENABLE_PRIVATE_API: bool>
    rpc_api::node::get_block::RpcServer<Bool<false>>
    for RpcServerImpl<ENABLE_PRIVATE_API>
{
    async fn get_block(
        &self,
        block_hash: coinshift::types::BlockHash,
        _verbose: Bool<false>,
    ) -> RpcResult<
        Option<<Bool<false> as rpc_api::node::get_block::Verbosity>::Response>,
    > {
        let Some(header) = self
            .app
            .node
            .try_get_header(block_hash)
            .map_err(custom_err)?
        else {
            return Ok(None);
        };
        let body = self.app.node.get_body(block_hash).map_err(custom_err)?;
        let block = coinshift::types::Block { header, body };
        Ok(Some(block))
    }
}

#[async_trait]
impl<const ENABLE_PRIVATE_API: bool>
    rpc_api::node::get_block::RpcServer<Bool<true>>
    for RpcServerImpl<ENABLE_PRIVATE_API>
{
    async fn get_block(
        &self,
        block_hash: coinshift::types::BlockHash,
        _verbose: Bool<true>,
    ) -> RpcResult<
        Option<<Bool<true> as rpc_api::node::get_block::Verbosity>::Response>,
    > {
        let Some(header) = self
            .app
            .node
            .try_get_header(block_hash)
            .map_err(custom_err)?
        else {
            return Ok(None);
        };
        let coinshift::types::Body {
            coinbase,
            transactions,
            authorizations,
        } = self.app.node.get_body(block_hash).map_err(custom_err)?;
        let transactions_verbose = transactions
            .into_iter()
            .map(|tx| {
                Ok(coinshift_app_rpc_api::node::TransactionVerbose {
                    canonical_bytes: tx.canonical_bytes()?,
                    tx,
                })
            })
            .collect::<std::io::Result<_>>()
            .map_err(custom_err)?;
        let body = coinshift_app_rpc_api::node::get_block::BodyVerbose {
            coinbase,
            transactions: transactions_verbose,
            authorizations,
        };
        let block_verbose =
            coinshift_app_rpc_api::node::get_block::BlockVerbose {
                header,
                body,
            };
        Ok(Some(block_verbose))
    }
}

#[async_trait]
impl<const ENABLE_PRIVATE_API: bool> rpc_api::node::RpcServer
    for RpcServerImpl<ENABLE_PRIVATE_API>
{
    async fn connect_block(
        &self,
        block: Block,
        main_block_hash: bitcoin::BlockHash,
    ) -> RpcResult<bool> {
        self.app
            .local_pool
            .spawn_pinned({
                let app = self.app.clone();
                move || async move {
                    app.connect_block(block, main_block_hash)
                        .await
                        .map_err(custom_err)
                }
            })
            .await
            .unwrap()
    }

    async fn get_block_hash(
        &self,
        height: u32,
    ) -> RpcResult<Option<coinshift::types::BlockHash>> {
        self.app.node.try_get_block_hash(height).map_err(custom_err)
    }

    async fn get_block_index(
        &self,
        block_hash: coinshift::types::BlockHash,
    ) -> RpcResult<BlockIndex> {
        let (body, events) = self
            .app
            .node
            .get_block_index(block_hash)
            .map_err(custom_err)?;
        let txs = body
            .transactions
            .iter()
            .map(BlockIndexTx::new)
            .collect::<Result<_, _>>()
            .map_err(custom_err)?;
        Ok(BlockIndex::new(txs, events))
    }

    async fn get_best_sidechain_block_hash(
        &self,
    ) -> RpcResult<Option<coinshift::types::BlockHash>> {
        self.app.node.try_get_tip().map_err(custom_err)
    }

    async fn get_best_mainchain_block_hash(
        &self,
    ) -> RpcResult<Option<bitcoin::BlockHash>> {
        let Some(sidechain_hash) =
            self.app.node.try_get_tip().map_err(custom_err)?
        else {
            // No sidechain tip, so no best mainchain block hash.
            return Ok(None);
        };
        let block_hash = self
            .app
            .node
            .get_best_main_verification(sidechain_hash)
            .map_err(custom_err)?;
        Ok(Some(block_hash))
    }

    async fn get_bmm_inclusions(
        &self,
        block_hash: coinshift::types::BlockHash,
    ) -> RpcResult<Vec<bitcoin::BlockHash>> {
        self.app
            .node
            .get_bmm_inclusions(block_hash)
            .map_err(custom_err)
    }

    async fn get_stxos(
        &self,
        addresses: HashSet<Address>,
    ) -> RpcResult<Vec<PointedOutput<SpentOutput>>> {
        let res = self
            .app
            .node
            .get_stxos_by_addresses(&addresses)
            .map_err(custom_err)?
            .into_iter()
            .map(|(outpoint, output)| PointedOutput { outpoint, output })
            .collect();
        Ok(res)
    }

    async fn get_swap_reservation(
        &self,
        swap_id: SwapId,
    ) -> RpcResult<Option<SwapReservation>> {
        let rotxn = self.app.node.env().read_txn().map_err(custom_err)?;
        self.app
            .node
            .state()
            .get_swap_reservation(&rotxn, &swap_id)
            .map_err(custom_err)
    }

    async fn get_transaction(
        &self,
        txid: Txid,
    ) -> RpcResult<Option<rpc_api::node::GetTransactionResponse>> {
        let res =
            self.app
                .node
                .try_get_transaction(txid)
                .map_err(custom_err)?
                .map(|(tx, block_hash)| {
                    rpc_api::node::GetTransactionResponse { tx, block_hash }
                });
        Ok(res)
    }

    async fn get_utxos(
        &self,
        addresses: HashSet<Address>,
    ) -> RpcResult<Vec<PointedOutput>> {
        let res = self
            .app
            .node
            .get_utxos_by_addresses(&addresses)
            .map_err(custom_err)?
            .into_iter()
            .map(|(outpoint, output)| PointedOutput { outpoint, output })
            .collect();
        Ok(res)
    }

    async fn get_withdrawal_bundle(
        &self,
        m6id: M6id,
    ) -> RpcResult<Option<rpc_api::node::GetWithdrawalBundleResponse>> {
        let Some((bundle_info, bundle_status)) = self
            .app
            .node
            .try_get_withdrawal_bundle(&m6id)
            .map_err(custom_err)?
        else {
            return Ok(None);
        };
        let response = rpc_api::node::GetWithdrawalBundleResponse {
            info: bundle_info,
            status: bundle_status,
        };
        Ok(Some(response))
    }

    async fn getblockcount(&self) -> RpcResult<u32> {
        let height = self.app.node.try_get_height().map_err(custom_err)?;
        let block_count = height.map_or(0, |height| height + 1);
        Ok(block_count)
    }

    async fn latest_failed_withdrawal_bundle_height(
        &self,
    ) -> RpcResult<Option<u32>> {
        let height = self
            .app
            .node
            .get_latest_failed_withdrawal_bundle_height()
            .map_err(custom_err)?;
        Ok(height)
    }

    async fn list_mempool(&self) -> RpcResult<Vec<MempoolTx>> {
        let txs = self.app.node.get_all_transactions().map_err(custom_err)?;
        txs.into_iter()
            .map(|authorized| MempoolTx::new(authorized.transaction))
            .collect::<Result<_, _>>()
            .map_err(custom_err)
    }

    async fn list_peers(&self) -> RpcResult<Vec<Peer>> {
        let peers = self.app.node.get_active_peers();
        Ok(peers)
    }

    async fn list_utxos(&self) -> RpcResult<Vec<PointedOutput>> {
        let utxos = self.app.node.get_all_utxos().map_err(custom_err)?;
        let res = utxos
            .into_iter()
            .map(|(outpoint, output)| PointedOutput { outpoint, output })
            .collect();
        Ok(res)
    }

    async fn pending_withdrawal_bundle(
        &self,
    ) -> RpcResult<Option<WithdrawalBundle>> {
        self.app
            .node
            .try_get_pending_withdrawal_bundle()
            .map_err(custom_err)
    }

    async fn sidechain_wealth_sats(&self) -> RpcResult<u64> {
        let sidechain_wealth =
            self.app.node.get_sidechain_wealth().map_err(custom_err)?;
        Ok(sidechain_wealth.to_sat())
    }

    async fn submit_transaction(
        &self,
        mut transaction: coinshift::types::AuthorizedTransaction,
    ) -> RpcResult<Txid> {
        let () = self
            .app
            .submit_transaction(&mut transaction)
            .map_err(custom_err)?;
        Ok(transaction.transaction.txid())
    }
}

#[async_trait]
impl<const ENABLE_PRIVATE_API: bool> rpc_api::events::RpcServer
    for RpcServerImpl<ENABLE_PRIVATE_API>
{
    async fn subscribe_events(
        &self,
        pending: PendingSubscriptionSink,
    ) -> SubscriptionResult {
        let mut events_rx = self.app.node.subscribe_events();
        let sink = pending.accept().await?;
        loop {
            let event = tokio::select! {
                () = sink.closed() => return Ok(()),
                event = events_rx.recv() => event,
            };
            let event = match event {
                Ok(event) => event,
                Err(RecvError::Lagged(_)) => {
                    return Err("subscriber lagged behind the events".into());
                }
                Err(RecvError::Closed) => {
                    return Err("event channel closed".into());
                }
            };
            let msg = SubscriptionMessage::new(
                sink.method_name(),
                sink.subscription_id(),
                &event,
            )?;
            if sink.send(msg).await.is_err() {
                return Ok(());
            }
        }
    }
}

#[async_trait]
impl rpc_api::wallet::RpcServer for RpcServerImpl<true> {
    async fn balance(&self) -> RpcResult<Balance> {
        let (spend_height, main_height) =
            self.app.node.get_spend_heights().map_err(custom_err)?;
        self.app
            .wallet
            .get_balance(
                spend_height,
                main_height,
                self.app.spend_zero_conf_change,
            )
            .map_err(custom_err)
    }

    async fn create_deposit(
        &self,
        address: Address,
        value_sats: u64,
        fee_sats: u64,
    ) -> RpcResult<bitcoin::Txid> {
        let app = self.app.clone();
        tokio::task::spawn_blocking(move || {
            app.deposit_blocking(
                address,
                bitcoin::Amount::from_sat(value_sats),
                bitcoin::Amount::from_sat(fee_sats),
            )
            .map_err(custom_err)
        })
        .await
        .unwrap()
    }

    async fn create_transfer(
        &self,
        dest: Address,
        value_sats: u64,
        fee_sats: u64,
    ) -> RpcResult<Txid> {
        let accumulator =
            self.app.node.get_tip_accumulator().map_err(custom_err)?;
        let (spend_height, main_height) =
            self.app.node.get_spend_heights().map_err(custom_err)?;
        let tx = self
            .app
            .wallet
            .create_transaction(
                &accumulator,
                spend_height,
                main_height,
                self.app.spend_zero_conf_change,
                dest,
                Amount::from_sat(value_sats),
                Amount::from_sat(fee_sats),
                |outpoint| self.app.is_output_locked_to_swap(outpoint),
            )
            .map_err(custom_err)?;
        let txid = tx.txid();
        let () = self.app.sign_and_send(tx).map_err(custom_err)?;
        Ok(txid)
    }

    async fn create_transfer_many(
        &self,
        dests: TransferDests,
        fee_sats: u64,
    ) -> RpcResult<Txid> {
        let dests = dests
            .0
            .into_iter()
            .map(|(address, value_sats)| {
                (address, Amount::from_sat(value_sats))
            })
            .collect();
        let accumulator =
            self.app.node.get_tip_accumulator().map_err(custom_err)?;
        let (spend_height, main_height) =
            self.app.node.get_spend_heights().map_err(custom_err)?;
        let tx = self
            .app
            .wallet
            .create_transaction_many(
                spend_height,
                main_height,
                self.app.spend_zero_conf_change,
                &accumulator,
                &dests,
                Amount::from_sat(fee_sats),
                |outpoint| self.app.is_output_locked_to_swap(outpoint),
            )
            .map_err(custom_err)?;
        let txid = tx.txid();
        let () = self.app.sign_and_send(tx).map_err(custom_err)?;
        Ok(txid)
    }

    async fn create_withdrawal(
        &self,
        mainchain_address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
        amount_sats: u64,
        fee_sats: u64,
        mainchain_fee_sats: u64,
    ) -> RpcResult<Txid> {
        let accumulator =
            self.app.node.get_tip_accumulator().map_err(custom_err)?;
        let (spend_height, main_height) =
            self.app.node.get_spend_heights().map_err(custom_err)?;
        let tx = self
            .app
            .wallet
            .create_withdrawal(
                &accumulator,
                spend_height,
                main_height,
                self.app.spend_zero_conf_change,
                mainchain_address,
                Amount::from_sat(amount_sats),
                Amount::from_sat(mainchain_fee_sats),
                Amount::from_sat(fee_sats),
                |outpoint| self.app.is_output_locked_to_swap(outpoint),
            )
            .map_err(custom_err)?;
        let txid = tx.txid();
        let () = self.app.sign_and_send(tx).map_err(custom_err)?;
        Ok(txid)
    }

    async fn format_deposit_address(
        &self,
        address: Address,
    ) -> RpcResult<String> {
        let deposit_address = address.format_for_deposit();
        Ok(deposit_address)
    }

    async fn generate_mnemonic(&self) -> RpcResult<String> {
        let mnemonic = bip39::Mnemonic::new(
            bip39::MnemonicType::Words12,
            bip39::Language::English,
        );
        Ok(mnemonic.to_string())
    }

    async fn get_block_template(
        &self,
    ) -> RpcResult<rpc_api::wallet::GetBlockTemplateResponse> {
        let template = self
            .app
            .local_pool
            .spawn_pinned({
                let app = self.app.clone();
                move || async move {
                    app.get_block_template().await.map_err(custom_err)
                }
            })
            .await
            .unwrap()?;
        Ok(rpc_api::wallet::GetBlockTemplateResponse {
            critical_hash: template.header.hash(),
            block: Block {
                header: template.header,
                body: template.body,
            },
            fees_sats: template.fees.to_sat(),
        })
    }

    async fn get_new_address(&self) -> RpcResult<Address> {
        self.app.wallet.get_new_address().map_err(custom_err)
    }

    async fn get_wallet_addresses(&self) -> RpcResult<Vec<Address>> {
        let mut res =
            self.app.wallet.get_issued_addresses().map_err(custom_err)?;
        res.sort_by_key(|addr| addr.as_base58());
        Ok(res)
    }

    async fn get_wallet_utxos(&self) -> RpcResult<Vec<PointedOutput>> {
        let utxos = self.app.wallet.get_utxos().map_err(custom_err)?;
        let utxos = utxos
            .into_iter()
            .map(|(outpoint, output)| PointedOutput { outpoint, output })
            .collect();
        Ok(utxos)
    }

    async fn get_unconfirmed_wallet_utxos(
        &self,
    ) -> RpcResult<Vec<PointedOutput>> {
        let utxos = self
            .app
            .wallet
            .get_unconfirmed_utxos()
            .map_err(custom_err)?;
        let utxos = utxos
            .into_iter()
            .map(|(outpoint, output)| PointedOutput { outpoint, output })
            .collect();
        Ok(utxos)
    }

    async fn mine(&self, fee: Option<u64>) -> RpcResult<()> {
        let fee = fee.map(bitcoin::Amount::from_sat);
        self.app
            .local_pool
            .spawn_pinned({
                let app = self.app.clone();
                move || async move { app.mine(fee).await.map_err(custom_err) }
            })
            .await
            .unwrap()
    }

    async fn set_seed_from_mnemonic(
        &self,
        mnemonic: String,
        passphrase: Option<String>,
    ) -> RpcResult<()> {
        self.app
            .wallet
            .set_seed_from_mnemonic(
                &mnemonic,
                passphrase.as_deref().unwrap_or_default(),
            )
            .map_err(custom_err)
    }

    async fn sign_transaction(
        &self,
        transaction: coinshift::types::Transaction,
        broadcast: Option<bool>,
    ) -> RpcResult<coinshift::types::AuthorizedTransaction> {
        let mut authorized = self
            .app
            .wallet
            .authorize(rand::rng(), transaction)
            .map_err(custom_err)?;
        if let Some(true) = broadcast {
            let () = self
                .app
                .submit_transaction(&mut authorized)
                .map_err(custom_err)?;
        }
        Ok(authorized)
    }
}

impl RpcServerImpl<true> {
    /// Refuse a swap that this wallet did not create. Only the creator can
    /// cancel a swap.
    fn check_swap_creator(&self, swap_id: &SwapId) -> anyhow::Result<()> {
        let rotxn = self
            .app
            .node
            .env()
            .read_txn()
            .map_err(coinshift::node::Error::from)?;
        let swap = self
            .app
            .node
            .state()
            .get_swap(&rotxn, swap_id)?
            .ok_or(state::Error::SwapNotFound { swap_id: *swap_id })?;
        let creator = match &swap.l2_creator_address {
            Some(addr) => *addr,
            None => return Err(state::Error::SwapNotCreator.into()),
        };
        let our_addresses = self.app.wallet.get_addresses()?;
        if our_addresses.contains(&creator) {
            Ok(())
        } else {
            Err(state::Error::SwapNotCreator.into())
        }
    }
}

#[async_trait]
impl rpc_api::coinshift::RpcServer for RpcServerImpl<true> {
    async fn mainchain_sync_progress(
        &self,
    ) -> RpcResult<MainchainSyncProgress> {
        Ok(self.app.node.mainchain_sync_progress())
    }

    async fn create_swap(
        &self,
        parent_chain: ParentChainType,
        l1_recipient_address: String,
        l1_amount_sats: u64,
        l2_recipient: Option<Address>, // Optional - None = open swap
        l2_amount_sats: u64,
        required_confirmations: Option<u32>,
        fee_sats: u64,
    ) -> RpcResult<(SwapId, Txid)> {
        let accumulator =
            self.app.node.get_tip_accumulator().map_err(custom_err)?;

        let (spend_height, main_height) =
            self.app.node.get_spend_heights().map_err(custom_err)?;
        let (tx, swap_id) = self
            .app
            .wallet
            .create_swap_create_tx(
                &accumulator,
                spend_height,
                main_height,
                parent_chain,
                l1_recipient_address,
                Amount::from_sat(l1_amount_sats),
                l2_recipient, // Optional
                Amount::from_sat(l2_amount_sats),
                required_confirmations,
                Amount::from_sat(fee_sats),
                |outpoint| self.app.is_output_locked_to_swap(outpoint),
            )
            .map_err(custom_err)?;
        let txid = tx.txid();
        self.app.sign_and_send(tx).map_err(custom_err)?;
        self.app.node.add_created_pending_swap(swap_id);
        Ok((swap_id, txid))
    }

    async fn reconstruct_swaps(&self) -> RpcResult<u32> {
        let mut rwtxn = self.app.node.env().write_txn().map_err(custom_err)?;
        let count = self
            .app
            .node
            .state()
            .reconstruct_swaps_from_blockchain(
                &mut rwtxn,
                self.app.node.archive(),
                None, // Use current tip
            )
            .map_err(custom_err)?;
        rwtxn.commit().map_err(custom_err)?;
        Ok(count)
    }

    async fn update_swap_l1_txid(
        &self,
        swap_id: SwapId,
        l1_txid_hex: String,
        confirmations: u32,
        l2_claimer_address: Option<Address>,
    ) -> RpcResult<()> {
        let l1_txid =
            SwapTxId::from_hex(&l1_txid_hex).map_err(custom_err_msg)?;

        let mut rwtxn = self.app.node.env().write_txn().map_err(custom_err)?;

        // Get current sidechain block hash and height for reference
        let block_hash = self
            .app
            .node
            .state()
            .try_get_tip(&rwtxn)
            .map_err(custom_err)?
            .ok_or_else(|| custom_err_msg("No tip found"))?;
        let block_height = self
            .app
            .node
            .state()
            .try_get_height(&rwtxn)
            .map_err(custom_err)?
            .ok_or_else(|| custom_err_msg("No tip height found"))?;

        self.app
            .node
            .state()
            .update_swap_l1_txid(
                &mut rwtxn,
                &swap_id,
                l1_txid,
                confirmations,
                None, // l1_claimer_address
                l2_claimer_address,
                block_hash,
                block_height,
            )
            .map_err(custom_err)?;
        rwtxn.commit().map_err(custom_err)?;
        Ok(())
    }

    async fn get_swap_status(
        &self,
        swap_id: SwapId,
    ) -> RpcResult<Option<Swap>> {
        let rotxn = self.app.node.env().read_txn().map_err(custom_err)?;
        let swap = self
            .app
            .node
            .state()
            .get_swap(&rotxn, &swap_id)
            .map_err(custom_err)?;
        Ok(swap)
    }

    async fn accept_swap(
        &self,
        swap_id: SwapId,
        l2_claimer_address: Option<Address>,
        fee_sats: Option<u64>,
    ) -> RpcResult<Txid> {
        let accumulator =
            self.app.node.get_tip_accumulator().map_err(custom_err)?;

        let tx = self
            .app
            .wallet
            .create_swap_accept_tx(
                &accumulator,
                swap_id,
                l2_claimer_address,
                Amount::from_sat(fee_sats.unwrap_or(0)),
                |outpoint| self.app.is_output_locked_to_swap(outpoint),
            )
            .map_err(custom_err)?;
        let txid = tx.txid();
        self.app.sign_and_send(tx).map_err(custom_err)?;
        Ok(txid)
    }

    async fn l1_payment_commitment(
        &self,
        swap_id: SwapId,
        l2_claimer_address: Address,
    ) -> RpcResult<String> {
        let commitment =
            state::l1_proof::payment_commitment(&swap_id, &l2_claimer_address);
        Ok(const_hex::encode(commitment))
    }

    async fn claim_swap(
        &self,
        swap_id: SwapId,
        l2_claimer_address: Option<Address>,
        l1_proof: Option<String>,
    ) -> RpcResult<Txid> {
        let l1_proof = l1_proof
            .map(const_hex::decode)
            .transpose()
            .map_err(custom_err)?;
        let app = self.app.clone();
        let tx = tokio::task::spawn_blocking(move || {
            app.build_swap_claim(swap_id, l2_claimer_address, l1_proof)
        })
        .await
        .map_err(custom_err)?
        .map_err(custom_err)?;
        let txid = tx.txid();
        self.app.sign_and_send(tx).map_err(custom_err)?;
        Ok(txid)
    }

    async fn list_swaps(&self) -> RpcResult<Vec<Swap>> {
        let rotxn = self.app.node.env().read_txn().map_err(custom_err)?;
        let swaps = self
            .app
            .node
            .state()
            .load_all_swaps(&rotxn)
            .map_err(custom_err)?;
        Ok(swaps)
    }

    async fn list_swaps_by_recipient(
        &self,
        recipient: Address,
    ) -> RpcResult<Vec<Swap>> {
        let rotxn = self.app.node.env().read_txn().map_err(custom_err)?;
        let swaps = self
            .app
            .node
            .state()
            .get_swaps_by_recipient(&rotxn, &recipient)
            .map_err(custom_err)?;
        Ok(swaps)
    }

    async fn cancel_swap(
        &self,
        swap_id: SwapId,
        fee_sats: Option<u64>,
    ) -> RpcResult<Txid> {
        let () = self.check_swap_creator(&swap_id).map_err(custom_err)?;
        let tx = self
            .app
            .build_swap_cancel(swap_id, Amount::from_sat(fee_sats.unwrap_or(0)))
            .map_err(custom_err)?;
        let txid = tx.txid();
        self.app.sign_and_send(tx).map_err(custom_err)?;
        Ok(txid)
    }
}

#[derive(Clone, Debug)]
struct RequestIdMaker;

impl MakeRequestId for RequestIdMaker {
    fn make_request_id<B>(
        &mut self,
        _: &http::Request<B>,
    ) -> Option<RequestId> {
        use uuid::Uuid;
        // the 'simple' format renders the UUID with no dashes, which
        // makes for easier copy/pasting.
        let id = Uuid::new_v4();
        let id = id.as_simple();
        let id = format!("req_{id}"); // prefix all IDs with "req_", to make them easier to identify

        let Ok(header_value) = http::HeaderValue::from_str(&id) else {
            return None;
        };

        Some(RequestId::new(header_value))
    }
}

/// Refuses a request on a loopback address whose `Host` names another
/// site, so a web page cannot reach the RPC through DNS rebinding.
fn loopback_host_filter(addr: SocketAddr) -> anyhow::Result<HostFilterLayer> {
    if !addr.ip().is_loopback() {
        return Ok(HostFilterLayer::disable());
    }
    Ok(HostFilterLayer::new([
        "localhost:*",
        "127.0.0.1:*",
        "[::1]:*",
    ])?)
}

pub struct ServerAddesses {
    pub _rpc_addr: SocketAddr,
    pub _private_rpc_addr: SocketAddr,
}

pub async fn run_server(
    app: App,
    private_rpc_addr: SocketAddr,
    rpc_addr: SocketAddr,
    rpc_cookie_path: PathBuf,
) -> anyhow::Result<ServerAddesses> {
    const REQUEST_ID_HEADER: &str = "x-request-id";

    let rpc_token = rpc_auth::load_or_create_cookie(&rpc_cookie_path)?;

    // Ordering here matters! Order here is from official docs on request IDs tracings
    // https://docs.rs/tower-http/latest/tower_http/request_id/index.html#using-trace
    let tracer = || {
        tower::ServiceBuilder::new()
            .layer(SetRequestIdLayer::new(
                http::HeaderName::from_static(REQUEST_ID_HEADER),
                RequestIdMaker,
            ))
            .layer(
                TraceLayer::new_for_http()
                    .make_span_with(move |request: &http::Request<_>| {
                        let request_id = request
                            .headers()
                            .get(http::HeaderName::from_static(
                                REQUEST_ID_HEADER,
                            ))
                            .and_then(|h| h.to_str().ok())
                            .filter(|s| !s.is_empty());

                        tracing::span!(
                            tracing::Level::DEBUG,
                            "request",
                            method = %request.method(),
                            uri = %request.uri(),
                            request_id , // this is needed for the record call below to work
                        )
                    })
                    .on_request(())
                    .on_eos(())
                    .on_response(
                        DefaultOnResponse::new().level(tracing::Level::INFO),
                    )
                    .on_failure(
                        DefaultOnFailure::new().level(tracing::Level::ERROR),
                    ),
            )
            .layer(PropagateRequestIdLayer::new(http::HeaderName::from_static(
                REQUEST_ID_HEADER,
            )))
            .into_inner()
    };

    let http_middleware = |addr| -> anyhow::Result<_> {
        Ok(tower::ServiceBuilder::new()
            .layer(tracer())
            .layer(loopback_host_filter(addr)?)
            .layer(rpc_auth::BearerAuthLayer::new(&rpc_token))
            .layer(CorsLayer::permissive()))
    };
    let public_module = {
        let rpc_server_impl = RpcServerImpl::<false> { app: app.clone() };
        let mut rpc_module =
            rpc_api::open_api::RpcServer::into_rpc(rpc_server_impl.clone());
        rpc_module.merge(
            rpc_api::node::get_block::untyped::RpcServer::into_rpc(
                rpc_server_impl.clone(),
            ),
        )?;
        rpc_module.merge(rpc_api::events::RpcServer::into_rpc(
            rpc_server_impl.clone(),
        ))?;
        rpc_module
            .merge(rpc_api::node::RpcServer::into_rpc(rpc_server_impl))?;
        rpc_module
    };
    let require_auth = rpc_auth::RequireAuthLayer::new(
        &rpc_cookie_path,
        public_module.method_names(),
    );
    let rpc_middleware = || {
        RpcServiceBuilder::new()
            .layer(RedactingLoggerLayer::new(1024))
            .layer(require_auth.clone())
    };

    let server = Server::builder()
        .set_http_middleware(http_middleware(rpc_addr)?)
        .set_rpc_middleware(rpc_middleware())
        .build(rpc_addr)
        .await?;
    let rpc_server_addr = server.local_addr()?;

    let (_task_handle, server_addrs) = if private_rpc_addr != rpc_addr {
        let private_rpc_server = Server::builder()
            .set_http_middleware(http_middleware(private_rpc_addr)?)
            .set_rpc_middleware(rpc_middleware())
            .build(private_rpc_addr)
            .await?;
        let private_rpc_server_addr = private_rpc_server.local_addr()?;

        let rpc_server_handle = server.start(public_module);
        let private_only_rpc_server_handle = {
            let rpc_server_impl = RpcServerImpl::<true> { app };
            let mut rpc_module = rpc_api::open_api::RpcServer::into_rpc(
                PrivateOnlyRpcServerImpl,
            );
            rpc_module.merge(
                rpc_api::node::get_block::untyped::RpcServer::into_rpc(
                    rpc_server_impl.clone(),
                ),
            )?;
            rpc_module.merge(rpc_api::node::PrivateRpcServer::into_rpc(
                rpc_server_impl.clone(),
            ))?;
            rpc_module.merge(rpc_api::wallet::RpcServer::into_rpc(
                rpc_server_impl.clone(),
            ))?;
            rpc_module.merge(rpc_api::coinshift::RpcServer::into_rpc(
                rpc_server_impl,
            ))?;
            private_rpc_server.start(rpc_module)
        };
        let server_addrs = ServerAddesses {
            _rpc_addr: rpc_server_addr,
            _private_rpc_addr: private_rpc_server_addr,
        };
        let task_handle = tokio::spawn(async {
            tokio::select! {
                () = rpc_server_handle.stopped() => (),
                () = private_only_rpc_server_handle.stopped() => (),
            }
        });
        (task_handle, server_addrs)
    } else {
        let rpc_server_impl = RpcServerImpl::<true> { app };
        let mut rpc_module =
            rpc_api::open_api::RpcServer::into_rpc(rpc_server_impl.clone());
        rpc_module.merge(rpc_api::node::PrivateRpcServer::into_rpc(
            rpc_server_impl.clone(),
        ))?;
        rpc_module.merge(
            rpc_api::node::get_block::untyped::RpcServer::into_rpc(
                rpc_server_impl.clone(),
            ),
        )?;
        rpc_module.merge(rpc_api::events::RpcServer::into_rpc(
            rpc_server_impl.clone(),
        ))?;
        rpc_module.merge(rpc_api::node::RpcServer::into_rpc(
            rpc_server_impl.clone(),
        ))?;
        rpc_module.merge(rpc_api::wallet::RpcServer::into_rpc(
            rpc_server_impl.clone(),
        ))?;
        rpc_module
            .merge(rpc_api::coinshift::RpcServer::into_rpc(rpc_server_impl))?;

        let server_addrs = ServerAddesses {
            _rpc_addr: rpc_server_addr,
            _private_rpc_addr: rpc_server_addr,
        };
        let handle = server.start(rpc_module);
        let task_handle = tokio::spawn(handle.stopped());
        (task_handle, server_addrs)
    };
    Ok(server_addrs)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use jsonrpsee::{RpcModule, server::Server};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::loopback_host_filter;

    async fn post_status_line(
        addr: SocketAddr,
        host: &str,
    ) -> anyhow::Result<String> {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let request = format!(
            "POST / HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream.write_all(request.as_bytes()).await?;
        let mut response = String::new();
        stream.read_to_string(&mut response).await?;
        Ok(response.lines().next().unwrap_or_default().to_owned())
    }

    /// A page that rebinds its domain to 127.0.0.1 sends its own name in
    /// `Host`.
    #[tokio::test]
    async fn loopback_rpc_refuses_a_foreign_host() -> anyhow::Result<()> {
        let addr = SocketAddr::from(([127, 0, 0, 1], 0));
        let server = Server::builder()
            .set_http_middleware(
                tower::ServiceBuilder::new().layer(loopback_host_filter(addr)?),
            )
            .build(addr)
            .await?;
        let addr = server.local_addr()?;
        let mut module = RpcModule::new(());
        module.register_method("ping", |_, _, _| "pong")?;
        let handle = server.start(module);

        let port = addr.port();
        assert!(
            post_status_line(addr, &format!("evil.example:{port}"))
                .await?
                .starts_with("HTTP/1.1 403")
        );
        for host in [format!("127.0.0.1:{port}"), format!("localhost:{port}")] {
            assert!(
                post_status_line(addr, &host)
                    .await?
                    .starts_with("HTTP/1.1 200")
            );
        }
        handle.stop()?;
        Ok(())
    }
}
