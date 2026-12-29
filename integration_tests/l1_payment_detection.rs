//! Test that a node with an L1 RPC config finds the L1 payment of a swap. The
//! recipient address is not in the wallet of the L1 node.

use std::time::Duration;

use bip300301_enforcer_integration_tests::{
    integration_test::deposit,
    setup::Sidechain as _,
    util::{AbortOnDrop, AsyncTrial, TestFailureCollector, TestFileRegistry},
};
use coinshift::{
    parent_chain_rpc::RpcConfig,
    types::{
        ParentChainType, SwapState, transaction::outpoint::DEPOSIT_MATURITY,
    },
};
use coinshift_app_rpc_api::{
    coinshift::RpcClient as _, wallet::RpcClient as _,
};
use futures::{
    FutureExt as _, StreamExt as _, channel::mpsc, future::BoxFuture,
};
use tokio::time::sleep;
use tracing::Instrument as _;

use crate::{
    setup::{Init, PostSetup},
    swap_creation::{cleanup_swapper, pay_swap_on_l1, setup},
    util::BinPaths,
};

const DEPOSIT_AMOUNT: bitcoin::Amount = bitcoin::Amount::from_sat(21_000_000);
const DEPOSIT_FEE: bitcoin::Amount = bitcoin::Amount::from_sat(1_000_000);
const L1_RECIPIENT: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
const SWAP_L2_AMOUNT: u64 = 10_000_000;
const SWAP_L1_AMOUNT: u64 = 5_000_000;
const SWAP_FEE: u64 = 1_000;

async fn l1_payment_detection_task(
    bin_paths: BinPaths,
    res_tx: mpsc::UnboundedSender<anyhow::Result<()>>,
) -> anyhow::Result<()> {
    let mut enforcer_post_setup = setup(&bin_paths, res_tx.clone()).await?;
    let mut sidechain = PostSetup::setup(
        Init {
            data_dir_suffix: Some("l1-payment-detection".to_owned()),
            l1_rpc_config: Some(RpcConfig {
                url: format!(
                    "http://127.0.0.1:{}",
                    enforcer_post_setup.rpc_port
                ),
                user: enforcer_post_setup.rpc_user.clone(),
                password: enforcer_post_setup.rpc_pass.clone(),
            }),
            ..Init::new(bin_paths.coinshift()?.clone())
        },
        &enforcer_post_setup,
        res_tx,
    )
    .await?;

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

    let (swap_id, _) = sidechain
        .rpc_client
        .create_swap(
            ParentChainType::Regtest,
            L1_RECIPIENT.to_owned(),
            SWAP_L1_AMOUNT,
            None,
            SWAP_L2_AMOUNT,
            Some(1),
            SWAP_FEE,
        )
        .await?;
    let () = sidechain.bmm_single(&mut enforcer_post_setup).await?;
    sleep(Duration::from_millis(500)).await;

    let claimer = sidechain.rpc_client.get_new_address().await?;
    let l1_txid = pay_swap_on_l1(
        &enforcer_post_setup,
        &sidechain,
        swap_id,
        claimer,
        L1_RECIPIENT,
        SWAP_L1_AMOUNT,
    )
    .await?;
    sleep(Duration::from_millis(500)).await;
    // The confirmations count from the mainchain parent of the sidechain tip
    let () = sidechain.bmm_single(&mut enforcer_post_setup).await?;

    const MAX_STATUS_CHECKS: usize = 30;
    let mut status_checks = 0;
    let swap = loop {
        let swap = sidechain
            .rpc_client
            .get_swap_status(swap_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Swap not found"))?;
        match swap.state {
            SwapState::ReadyToClaim => break swap,
            SwapState::Pending
            | SwapState::WaitingConfirmations(..)
            | SwapState::Completed
            | SwapState::Cancelled => (),
        }
        status_checks += 1;
        anyhow::ensure!(
            status_checks < MAX_STATUS_CHECKS,
            "The node did not find the L1 payment: {:?}",
            swap.state
        );
        sleep(Duration::from_secs(1)).await;
    };
    anyhow::ensure!(swap.l1_txid.to_hex() == l1_txid.to_string());
    anyhow::ensure!(swap.l2_claimer_address == Some(claimer));

    cleanup_swapper(sidechain, enforcer_post_setup).await
}

pub fn l1_payment_detection_trial(
    bin_paths: BinPaths,
    file_registry: TestFileRegistry,
    failure_collector: TestFailureCollector,
) -> AsyncTrial<BoxFuture<'static, anyhow::Result<()>>> {
    AsyncTrial::new(
        "l1_payment_detection",
        async move {
            let (res_tx, mut res_rx) = mpsc::unbounded();
            let _task: AbortOnDrop<()> = tokio::task::spawn({
                let res_tx = res_tx.clone();
                async move {
                    let res =
                        l1_payment_detection_task(bin_paths, res_tx.clone())
                            .await;
                    drop(res_tx.unbounded_send(res));
                }
                .in_current_span()
            })
            .into();
            res_rx.next().await.ok_or_else(|| {
                anyhow::anyhow!("Unexpected end of test task result stream")
            })?
        }
        .boxed(),
        file_registry,
        failure_collector,
    )
}
