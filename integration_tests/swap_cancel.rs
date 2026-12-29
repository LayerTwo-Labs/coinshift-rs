//! Test that the creator of an open swap cancels it on chain

use std::time::Duration;

use bip300301_enforcer_integration_tests::{
    integration_test::deposit,
    setup::{PostSetup as EnforcerPostSetup, Sidechain as _},
    util::{AbortOnDrop, AsyncTrial, TestFailureCollector, TestFileRegistry},
};
use coinshift::types::{
    GetValue as _, OutPoint, OutputContent, ParentChainType, SwapId, SwapState,
    transaction::outpoint::DEPOSIT_MATURITY,
};
use coinshift_app_rpc_api::{
    coinshift::RpcClient as _, node::RpcClient as _, wallet::RpcClient as _,
};
use futures::{
    FutureExt as _, StreamExt as _, channel::mpsc, future::BoxFuture,
};
use tokio::time::sleep;
use tracing::Instrument as _;

use crate::{
    setup::PostSetup,
    swap_creation::{cleanup_swapper, setup_swapper},
    util::BinPaths,
};

const ACCEPT_FUNDING: u64 = 100_000;
const CANCEL_FEE: u64 = 1_000;
const DEPOSIT_AMOUNT: bitcoin::Amount = bitcoin::Amount::from_sat(21_000_000);
const DEPOSIT_FEE: bitcoin::Amount = bitcoin::Amount::from_sat(1_000_000);
const L1_RECIPIENT: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
const SWAP_FEE: u64 = 1_000;
const SWAP_L1_AMOUNT: u64 = 5_000_000;
const SWAP_L2_AMOUNT: u64 = 5_000_000;
/// Time for the wallet task to see a new block
const WALLET_SYNC: Duration = Duration::from_millis(500);

/// Create an open swap from the node wallet, and mine it
async fn create_open_swap(
    sidechain: &mut PostSetup,
    enforcer_post_setup: &mut EnforcerPostSetup,
    l1_amount_sats: u64,
) -> anyhow::Result<SwapId> {
    let (swap_id, _txid) = sidechain
        .rpc_client
        .create_swap(
            ParentChainType::Regtest,
            L1_RECIPIENT.to_owned(),
            l1_amount_sats,
            None,
            SWAP_L2_AMOUNT,
            Some(1),
            SWAP_FEE,
        )
        .await?;
    sidechain.bmm_single(enforcer_post_setup).await?;
    sleep(WALLET_SYNC).await;
    Ok(swap_id)
}

async fn swap_cancel_task(
    bin_paths: BinPaths,
    res_tx: mpsc::UnboundedSender<anyhow::Result<()>>,
) -> anyhow::Result<()> {
    let (mut sidechain, mut enforcer_post_setup) =
        setup_swapper(&bin_paths, res_tx, "swap-cancel").await?;
    let deposit_address = sidechain.get_deposit_address().await?;
    let () = deposit(
        &mut enforcer_post_setup,
        &mut sidechain,
        &deposit_address,
        DEPOSIT_AMOUNT,
        DEPOSIT_FEE,
    )
    .await?;
    let () = sidechain
        .bmm(&mut enforcer_post_setup, DEPOSIT_MATURITY)
        .await?;
    tracing::info!("Deposited to sidechain successfully");

    let reserved_swap_id = create_open_swap(
        &mut sidechain,
        &mut enforcer_post_setup,
        SWAP_L1_AMOUNT,
    )
    .await?;
    let claimer = sidechain.rpc_client.get_new_address().await?;
    let _: coinshift::types::Txid = sidechain
        .rpc_client
        .create_transfer(claimer, ACCEPT_FUNDING, CANCEL_FEE)
        .await?;
    sidechain.bmm_single(&mut enforcer_post_setup).await?;
    sleep(WALLET_SYNC).await;
    let _: coinshift::types::Txid = sidechain
        .rpc_client
        .accept_swap(reserved_swap_id, Some(claimer), Some(0))
        .await?;
    sidechain.bmm_single(&mut enforcer_post_setup).await?;
    sleep(WALLET_SYNC).await;
    let reserved_cancel = sidechain
        .rpc_client
        .cancel_swap(reserved_swap_id, Some(CANCEL_FEE))
        .await;
    anyhow::ensure!(
        reserved_cancel.is_err(),
        "a cancel of a reserved swap must fail"
    );
    tracing::info!("Refused the cancel of a reserved swap");

    let swap_id = create_open_swap(
        &mut sidechain,
        &mut enforcer_post_setup,
        SWAP_L1_AMOUNT + 1,
    )
    .await?;
    let cancel_txid = sidechain
        .rpc_client
        .cancel_swap(swap_id, Some(CANCEL_FEE))
        .await?;
    sidechain.bmm_single(&mut enforcer_post_setup).await?;
    sleep(WALLET_SYNC).await;
    let block_hash = sidechain
        .rpc_client
        .get_transaction(cancel_txid)
        .await?
        .and_then(|tx| tx.block_hash);
    anyhow::ensure!(block_hash.is_some(), "{cancel_txid} was not mined");
    let swap = sidechain
        .rpc_client
        .get_swap_status(swap_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("swap {swap_id} not found"))?;
    anyhow::ensure!(
        swap.state == SwapState::Cancelled,
        "expected a cancelled swap, got {:?}",
        swap.state
    );
    let utxos = sidechain.rpc_client.list_utxos().await?;
    let escrow_left = utxos.iter().any(|utxo| match utxo.output.content {
        OutputContent::SwapPending {
            swap_id: escrow_swap_id,
            ..
        } => escrow_swap_id == swap_id.0,
        OutputContent::Value(_) | OutputContent::Withdrawal { .. } => false,
    });
    anyhow::ensure!(!escrow_left, "the cancel must spend the escrow");
    let refund = OutPoint::Regular {
        txid: cancel_txid,
        vout: 0,
    };
    let wallet_utxos = sidechain.rpc_client.get_wallet_utxos().await?;
    let refund_value = wallet_utxos
        .iter()
        .find(|utxo| utxo.outpoint == refund)
        .map(|utxo| utxo.output.get_value());
    anyhow::ensure!(
        refund_value
            == Some(bitcoin::Amount::from_sat(SWAP_L2_AMOUNT - CANCEL_FEE)),
        "the escrow less the fee must go back to the wallet, got {refund_value:?}"
    );
    tracing::info!(%swap_id, %cancel_txid, "Cancelled an open swap");

    let second_cancel = sidechain
        .rpc_client
        .cancel_swap(swap_id, Some(CANCEL_FEE))
        .await;
    anyhow::ensure!(
        second_cancel.is_err(),
        "a cancel of a cancelled swap must fail"
    );

    cleanup_swapper(sidechain, enforcer_post_setup).await
}

async fn swap_cancel(bin_paths: BinPaths) -> anyhow::Result<()> {
    let (res_tx, mut res_rx) = mpsc::unbounded();
    let _test_task: AbortOnDrop<()> = tokio::task::spawn({
        let res_tx = res_tx.clone();
        async move {
            let res = swap_cancel_task(bin_paths, res_tx.clone()).await;
            let _send_err: Result<(), _> = res_tx.unbounded_send(res);
        }
        .in_current_span()
    })
    .into();
    res_rx.next().await.ok_or_else(|| {
        anyhow::anyhow!("Unexpected end of test task result stream")
    })?
}

pub fn swap_cancel_trial(
    bin_paths: BinPaths,
    file_registry: TestFileRegistry,
    failure_collector: TestFailureCollector,
) -> AsyncTrial<BoxFuture<'static, anyhow::Result<()>>> {
    AsyncTrial::new(
        "swap_cancel",
        swap_cancel(bin_paths).boxed(),
        file_registry,
        failure_collector,
    )
}
