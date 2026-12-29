//! Test a transfer and a swap that a signer outside the node wallet builds
//! and signs, with only the rules in `coinshift_types`

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use bip300301_enforcer_integration_tests::{
    integration_test::deposit,
    setup::{PostSetup as EnforcerPostSetup, Sidechain as _},
    util::{AbortOnDrop, AsyncTrial, TestFailureCollector, TestFileRegistry},
};
use bitcoin::hex::{DisplayHex as _, FromHex as _};
use coinshift::types::{
    Address, Hash, OutPoint, Output, OutputContent, ParentChainType,
    PointedOutput, SwapId, SwapState, Transaction, TxData, Txid,
    authorization::{self, SigningKey, VerifyingKey},
    bip32, hash,
    l1_proof::{L1PaymentProof, payment_commitment},
    transaction::outpoint::DEPOSIT_MATURITY,
};
use coinshift_app_rpc_api::{
    coinshift::RpcClient as _, node::RpcClient as _, wallet::RpcClient as _,
};
use futures::{
    FutureExt as _, StreamExt as _, channel::mpsc, future::BoxFuture,
};
use jsonrpsee::{core::client::ClientT as _, rpc_params};
use tokio::time::sleep;
use tracing::Instrument as _;

use crate::{
    setup::PostSetup,
    swap_creation::{cleanup_swapper, setup_swapper},
    util::BinPaths,
};

const DEPOSIT_AMOUNT: bitcoin::Amount = bitcoin::Amount::from_sat(42_000_000);
const DEPOSIT_FEE: bitcoin::Amount = bitcoin::Amount::from_sat(1_000_000);
const EXTERNAL_SEED: [u8; 64] = [7; 64];
const FEE: bitcoin::Amount = bitcoin::Amount::from_sat(1_000);
const FUNDING: bitcoin::Amount = bitcoin::Amount::from_sat(10_000_000);
const L1_RECIPIENT: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
const SWAP_L1_AMOUNT: bitcoin::Amount = bitcoin::Amount::from_sat(5_000_000);
const SWAP_L2_AMOUNT: bitcoin::Amount = bitcoin::Amount::from_sat(5_000_000);
/// Time for the node tasks to see a new block
const SYNC_DELAY: Duration = Duration::from_millis(500);

/// A key that only this test holds
struct ExternalKey {
    address: Address,
    signing_key: SigningKey,
}

impl ExternalKey {
    fn derive(index: u32) -> anyhow::Result<Self> {
        let signing_key = bip32::derive_signing_key(&EXTERNAL_SEED, index)?;
        let address =
            authorization::get_address(VerifyingKey::from(&signing_key));
        Ok(Self {
            address,
            signing_key,
        })
    }

    /// Sign `transaction`, which spends only outputs of this key
    fn authorize(
        &self,
        transaction: Transaction,
    ) -> anyhow::Result<coinshift::types::AuthorizedTransaction> {
        let signers =
            vec![(self.address, &self.signing_key); transaction.inputs.len()];
        Ok(authorization::authorize(
            rand::rng(),
            &signers,
            transaction,
        )?)
    }
}

fn input(outpoint: OutPoint, output: Output) -> (OutPoint, Hash) {
    let utxo_hash = hash(&PointedOutput { outpoint, output });
    (outpoint, utxo_hash)
}

fn value_output(address: Address, value: bitcoin::Amount) -> Output {
    Output {
        address,
        content: OutputContent::Value(value),
    }
}

/// Pay `address` from the node wallet, mine the transfer, and return the
/// only UTXO of `address`
async fn fund(
    sidechain: &mut PostSetup,
    enforcer_post_setup: &mut EnforcerPostSetup,
    address: Address,
) -> anyhow::Result<(OutPoint, Output)> {
    let _: Txid = sidechain
        .rpc_client
        .create_transfer(address, FUNDING.to_sat(), FEE.to_sat())
        .await?;
    sidechain.bmm_single(enforcer_post_setup).await?;
    sleep(SYNC_DELAY).await;
    let utxos = sidechain
        .rpc_client
        .get_utxos(HashSet::from([address]))
        .await?;
    let [PointedOutput { outpoint, output }] = utxos.as_slice() else {
        anyhow::bail!("expected 1 utxo for {address}, found {}", utxos.len());
    };
    Ok((*outpoint, output.clone()))
}

/// Submit `transaction` and mine it
async fn submit_and_mine(
    sidechain: &mut PostSetup,
    enforcer_post_setup: &mut EnforcerPostSetup,
    transaction: coinshift::types::AuthorizedTransaction,
) -> anyhow::Result<Txid> {
    let expected_txid = transaction.transaction.txid();
    let txid = sidechain.rpc_client.submit_transaction(transaction).await?;
    anyhow::ensure!(txid == expected_txid);
    sidechain.bmm_single(enforcer_post_setup).await?;
    sleep(SYNC_DELAY).await;
    let block_hash = sidechain
        .rpc_client
        .get_transaction(txid)
        .await?
        .and_then(|tx| tx.block_hash);
    anyhow::ensure!(block_hash.is_some(), "{txid} was not mined");
    Ok(txid)
}

/// Pay the swap on L1 with a commitment to `claimer`, mine the payment, and
/// return the borsh-encoded `L1PaymentProof`
async fn pay_on_l1(
    enforcer_post_setup: &EnforcerPostSetup,
    swap_id: SwapId,
    claimer: Address,
) -> anyhow::Result<Vec<u8>> {
    #[derive(serde::Deserialize)]
    struct SendResponse {
        txid: bitcoin::Txid,
    }
    // A new regtest chain has no fee history, so the fee rate is explicit
    const FEE_RATE_SAT_VB: u32 = 1;
    let bitcoind_client = &enforcer_post_setup.bitcoind_client;
    let outputs = [
        HashMap::from([(
            L1_RECIPIENT,
            SWAP_L1_AMOUNT.to_string_in(bitcoin::Denomination::Bitcoin),
        )]),
        HashMap::from([(
            "data",
            payment_commitment(&swap_id, &claimer).to_lower_hex_string(),
        )]),
    ];
    let SendResponse { txid } = bitcoind_client
        .request(
            "send",
            rpc_params![outputs, None::<u32>, "unset", FEE_RATE_SAT_VB],
        )
        .await?;
    let address: String = bitcoind_client
        .request("getnewaddress", rpc_params![])
        .await?;
    let _block_hashes: Vec<bitcoin::BlockHash> = bitcoind_client
        .request("generatetoaddress", rpc_params![1, address])
        .await?;
    let merkle_block: String = bitcoind_client
        .request("gettxoutproof", rpc_params![[txid]])
        .await?;
    let raw_tx: String = bitcoind_client
        .request("getrawtransaction", rpc_params![txid])
        .await?;
    let proof = L1PaymentProof::new(
        Vec::from_hex(&merkle_block)?,
        Vec::from_hex(&raw_tx)?,
    );
    Ok(proof.to_bytes())
}

async fn external_signer_task(
    bin_paths: BinPaths,
    res_tx: mpsc::UnboundedSender<anyhow::Result<()>>,
) -> anyhow::Result<()> {
    let (mut sidechain, mut enforcer_post_setup) =
        setup_swapper(&bin_paths, res_tx, "external-signer").await?;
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

    let sender = ExternalKey::derive(1)?;
    let (outpoint, output) =
        fund(&mut sidechain, &mut enforcer_post_setup, sender.address).await?;
    let dest = sidechain.rpc_client.get_new_address().await?;
    let transfer = Transaction {
        inputs: vec![input(outpoint, output)].into(),
        proof: Default::default(),
        outputs: vec![value_output(dest, FUNDING - FEE)].into(),
        data: TxData::Regular,
    };
    let _: Txid = submit_and_mine(
        &mut sidechain,
        &mut enforcer_post_setup,
        sender.authorize(transfer)?,
    )
    .await?;
    let sender_utxos = sidechain
        .rpc_client
        .get_utxos(HashSet::from([sender.address]))
        .await?;
    anyhow::ensure!(sender_utxos.is_empty());
    tracing::info!("Mined externally signed transfer successfully");

    let seller = ExternalKey::derive(2)?;
    let buyer = ExternalKey::derive(3)?;
    let (seller_outpoint, seller_output) =
        fund(&mut sidechain, &mut enforcer_post_setup, seller.address).await?;
    let (buyer_outpoint, buyer_output) =
        fund(&mut sidechain, &mut enforcer_post_setup, buyer.address).await?;

    let swap_id = SwapId::from_l2_to_l1(
        L1_RECIPIENT,
        SWAP_L1_AMOUNT,
        &seller.address,
        None,
    );
    let escrow = Output {
        address: seller.address,
        content: OutputContent::SwapPending {
            value: SWAP_L2_AMOUNT,
            swap_id: swap_id.0,
        },
    };
    let swap_create = Transaction {
        inputs: vec![input(seller_outpoint, seller_output)].into(),
        proof: Default::default(),
        outputs: vec![
            escrow.clone(),
            value_output(seller.address, FUNDING - SWAP_L2_AMOUNT - FEE),
        ]
        .into(),
        data: TxData::SwapCreate {
            swap_id: swap_id.0,
            parent_chain: ParentChainType::Regtest,
            l1_txid_bytes: vec![0; 32],
            required_confirmations: 1,
            l2_recipient: None,
            l2_amount: SWAP_L2_AMOUNT.to_sat(),
            l1_recipient_address: L1_RECIPIENT.to_owned(),
            l1_amount: SWAP_L1_AMOUNT.to_sat(),
        },
    };
    let swap_create_txid = submit_and_mine(
        &mut sidechain,
        &mut enforcer_post_setup,
        seller.authorize(swap_create)?,
    )
    .await?;
    tracing::info!(%swap_id, "Mined externally signed swap create");

    let swap_accept = Transaction {
        inputs: vec![input(buyer_outpoint, buyer_output)].into(),
        proof: Default::default(),
        outputs: vec![value_output(buyer.address, FUNDING - FEE)].into(),
        data: TxData::SwapAccept {
            swap_id: swap_id.0,
            l2_claimer_address: buyer.address,
        },
    };
    let _: Txid = submit_and_mine(
        &mut sidechain,
        &mut enforcer_post_setup,
        buyer.authorize(swap_accept)?,
    )
    .await?;
    tracing::info!(%swap_id, "Mined externally signed swap accept");

    let proof = pay_on_l1(&enforcer_post_setup, swap_id, buyer.address).await?;
    sleep(SYNC_DELAY).await;
    // The confirmations count from the mainchain parent of the sidechain tip
    sidechain.bmm_single(&mut enforcer_post_setup).await?;
    sleep(SYNC_DELAY).await;
    let escrow_outpoint = OutPoint::Regular {
        txid: swap_create_txid,
        vout: 0,
    };
    let swap_claim = Transaction {
        inputs: vec![input(escrow_outpoint, escrow)].into(),
        proof: Default::default(),
        outputs: vec![value_output(buyer.address, SWAP_L2_AMOUNT)].into(),
        data: TxData::SwapClaim {
            swap_id: swap_id.0,
            l2_claimer_address: Some(buyer.address),
            proof_data: Some(proof),
        },
    };
    let _: Txid = submit_and_mine(
        &mut sidechain,
        &mut enforcer_post_setup,
        buyer.authorize(swap_claim)?,
    )
    .await?;
    let swap = sidechain
        .rpc_client
        .get_swap_status(swap_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("swap {swap_id} not found"))?;
    anyhow::ensure!(
        swap.state == SwapState::Completed,
        "expected a completed swap, got {:?}",
        swap.state
    );
    anyhow::ensure!(swap.l2_claimer_address == Some(buyer.address));
    tracing::info!(%swap_id, "Mined externally signed swap claim");

    cleanup_swapper(sidechain, enforcer_post_setup).await
}

async fn external_signer(bin_paths: BinPaths) -> anyhow::Result<()> {
    let (res_tx, mut res_rx) = mpsc::unbounded();
    let _test_task: AbortOnDrop<()> = tokio::task::spawn({
        let res_tx = res_tx.clone();
        async move {
            let res = external_signer_task(bin_paths, res_tx.clone()).await;
            let _send_err: Result<(), _> = res_tx.unbounded_send(res);
        }
        .in_current_span()
    })
    .into();
    res_rx.next().await.ok_or_else(|| {
        anyhow::anyhow!("Unexpected end of test task result stream")
    })?
}

pub fn external_signer_trial(
    bin_paths: BinPaths,
    file_registry: TestFileRegistry,
    failure_collector: TestFailureCollector,
) -> AsyncTrial<BoxFuture<'static, anyhow::Result<()>>> {
    AsyncTrial::new(
        "external_signer",
        external_signer(bin_paths).boxed(),
        file_registry,
        failure_collector,
    )
}
