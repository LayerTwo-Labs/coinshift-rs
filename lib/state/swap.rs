//! Swap validation and processing

use std::collections::{HashMap, HashSet};

use fallible_iterator::FallibleIterator as _;
use sneed::{RoTxn, RwTxn, db::error::Error as DbError};

use crate::{
    state::{
        Error, State, SwapDiagnostic,
        error::{InvalidSwapAccept, InvalidSwapCancel},
        l1_proof,
    },
    types::{
        Address, BlockHash, FilledTransaction, GetValue, OutPoint, OutPointKey,
        Output, OutputContent, ParentChainType, Swap, SwapDirection, SwapId,
        SwapReservation, SwapState, SwapTxId, Transaction, TxData, Txid,
    },
};

/// Total value of the outputs paying `recipient`.
fn amount_paid_to(
    transaction: &Transaction,
    recipient: &Address,
) -> Result<bitcoin::Amount, Error> {
    transaction
        .outputs
        .iter()
        .filter(|output| output.address == *recipient)
        .map(GetValue::get_value)
        .try_fold(bitcoin::Amount::ZERO, |acc, val| acc.checked_add(val))
        .ok_or_else(|| {
            Error::InvalidTransaction(
                "Output value overflow in SwapClaim".to_string(),
            )
        })
}

/// Validate a SwapCreate transaction
pub fn validate_swap_create(
    state: &State,
    rotxn: &RoTxn,
    transaction: &Transaction,
    filled_transaction: &FilledTransaction,
) -> Result<(), Error> {
    let TxData::SwapCreate {
        swap_id,
        parent_chain,
        l1_txid_bytes: _,
        required_confirmations: _,
        l2_recipient,
        l2_amount,
        l1_recipient_address,
        l1_amount,
    } = &transaction.data
    else {
        return Err(Error::InvalidTransaction(
            "Expected SwapCreate transaction".to_string(),
        ));
    };

    // 1. Verify swap ID matches computed ID
    let computed_swap_id = {
        // L2 → L1 swap
        // We need the sender's address - get it from the first input
        let first_input =
            filled_transaction.spent_utxos.first().ok_or_else(|| {
                Error::InvalidTransaction(
                    "SwapCreate must have inputs".to_string(),
                )
            })?;
        let l2_sender_address = first_input.address;
        SwapId::from_l2_to_l1(
            l1_recipient_address,
            bitcoin::Amount::from_sat(*l1_amount),
            &l2_sender_address,
            l2_recipient.as_ref(), // Now optional
        )
    };

    if computed_swap_id.0 != *swap_id {
        return Err(Error::InvalidTransaction(format!(
            "Swap ID mismatch: expected {}, computed {}",
            const_hex::encode(swap_id),
            computed_swap_id
        )));
    }

    // 2. Verify swap doesn't already exist
    if state.get_swap(rotxn, &computed_swap_id)?.is_some() {
        return Err(Error::InvalidTransaction(format!(
            "Swap {} already exists",
            computed_swap_id
        )));
    }

    // 3. Verify l2_amount > 0
    if *l2_amount == 0 {
        return Err(Error::InvalidTransaction(
            "L2 amount must be greater than zero".to_string(),
        ));
    }

    // 3b. A claim must prove the L1 payment, so the swap must target the
    // mainchain, with a recipient address that a payment can match.
    let parent_chain = *parent_chain;
    let mainchain = state.swap_parent_chain();
    if parent_chain != mainchain {
        return Err(Error::InvalidTransaction(format!(
            "Swaps on this sidechain must target {mainchain:?}, not \
             {parent_chain:?}"
        )));
    }
    let l1_address_valid = l1_recipient_address
        .parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
        .ok()
        .and_then(|addr| {
            addr.require_network(parent_chain.to_bitcoin_network()).ok()
        })
        .is_some();
    if !l1_address_valid {
        return Err(Error::InvalidTransaction(format!(
            "L1 recipient address {l1_recipient_address} is not a valid \
             {parent_chain:?} address"
        )));
    }

    // 4. Verify transaction has outputs
    if transaction.outputs.is_empty() {
        return Err(Error::InvalidTransaction(
            "Transaction must have at least one output".to_string(),
        ));
    }

    // 5. For L2 → L1 swaps, verify inputs aren't locked and sufficient funds
    // Check that no inputs are locked to another swap
    for (outpoint, _) in &transaction.inputs {
        if let Some(locked_swap_id) =
            state.is_output_locked_to_swap(rotxn, outpoint)?
            && locked_swap_id.0 != *swap_id
        {
            // Check if the locked swap exists and is valid
            match state.get_swap(rotxn, &locked_swap_id) {
                Ok(Some(_)) => {
                    // Swap exists and is valid - this is a real lock
                    return Err(Error::InvalidTransaction(format!(
                        "Input {} is locked to swap {}",
                        outpoint, locked_swap_id
                    )));
                }
                Ok(None) => {
                    // Swap doesn't exist - orphaned lock
                    return Err(Error::InvalidTransaction(format!(
                        "Input {} is locked to non-existent swap {} (orphaned lock). Please run cleanup_orphaned_locks to fix this.",
                        outpoint, locked_swap_id
                    )));
                }
                Err(err) => {
                    // Check if it's a deserialization error (corrupted swap)
                    let err_str = format!("{err:#}");
                    let err_debug = format!("{err:?}");
                    let is_deserialization_error = err_str.contains("Decoding")
                        || err_str.contains("InvalidTagEncoding")
                        || err_str.contains("deserialize")
                        || err_str.contains("bincode")
                        || err_str.contains("Borsh")
                        || err_debug.contains("Decoding")
                        || err_debug.contains("InvalidTagEncoding")
                        || err_debug.contains("deserialize");

                    if is_deserialization_error {
                        // Swap is corrupted - orphaned lock
                        return Err(Error::InvalidTransaction(format!(
                            "Input {} is locked to corrupted swap {} (orphaned lock). Please run cleanup_orphaned_locks to fix this.",
                            outpoint, locked_swap_id
                        )));
                    } else {
                        // Other database error - return original error
                        return Err(Error::InvalidTransaction(format!(
                            "Input {} is locked to swap {}, but error checking swap: {}",
                            outpoint, locked_swap_id, err
                        )));
                    }
                }
            }
        }
    }

    // Verify transaction spends at least l2_amount
    let total_input_value = filled_transaction
        .spent_utxos
        .iter()
        .map(crate::types::GetValue::get_value)
        .try_fold(bitcoin::Amount::ZERO, |acc, val| {
            acc.checked_add(val).ok_or(())
        })
        .map_err(|_| {
            Error::InvalidTransaction("Input value overflow".to_string())
        })?;

    let required_amount = bitcoin::Amount::from_sat(*l2_amount);
    if total_input_value < required_amount {
        return Err(Error::InvalidTransaction(format!(
            "Insufficient funds: need {}, have {}",
            required_amount, total_input_value
        )));
    }

    // The declared `l2_amount` becomes a consensus obligation once the swap is
    // saved: a claim must pay the recipient at least `swap.l2_amount`. Spending
    // enough inputs is not sufficient, since only the `SwapPending` outputs
    // carrying this swap's id are locked when the block connects; the rest is
    // change the creator keeps. Require those outputs to actually escrow the
    // declared amount, otherwise a creator could declare an inflated
    // `l2_amount` while locking a token value, leaving the L1 filler unable to
    // claim after having already paid on L1.
    let escrowed_value = transaction
        .outputs
        .iter()
        .filter_map(|output| match output.content {
            OutputContent::SwapPending {
                value,
                swap_id: output_swap_id,
            } if output_swap_id == *swap_id => Some(value),
            _ => None,
        })
        .try_fold(bitcoin::Amount::ZERO, |acc, val| {
            acc.checked_add(val).ok_or(())
        })
        .map_err(|_| {
            Error::InvalidTransaction(
                "SwapPending output value overflow".to_string(),
            )
        })?;

    if escrowed_value < required_amount {
        return Err(Error::InvalidTransaction(format!(
            "SwapCreate must lock at least {} in SwapPending outputs for swap {}, but locks {}",
            required_amount, computed_swap_id, escrowed_value
        )));
    }

    Ok(())
}

/// Height of the block currently being validated.
///
/// `try_get_height` returns the tip's height, so the block under validation is
/// the next one. `prevalidate_block`, `connect_block` and the mempool path all
/// run against the same tip, so they all agree on this value.
fn validating_height(state: &State, rotxn: &RoTxn) -> Result<u32, Error> {
    Ok(state.try_get_height(rotxn)?.map_or(0, |height| height + 1))
}

/// Validate a `SwapAccept`: a reservation of an open swap for a claimer.
///
/// Every rule here is decided from block data alone, so the reservation is
/// identical on every node. While it is live, only its claimer can get the
/// escrow (see [`validate_swap_claim_consensus`]).
pub fn validate_swap_accept(
    state: &State,
    rotxn: &RoTxn,
    transaction: &Transaction,
    filled_transaction: &FilledTransaction,
) -> Result<(), Error> {
    let TxData::SwapAccept {
        swap_id,
        l2_claimer_address,
    } = &transaction.data
    else {
        return Err(Error::InvalidTransaction(
            "Expected SwapAccept transaction".to_string(),
        ));
    };
    let swap_id = SwapId(*swap_id);

    // A reservation must not double as a way to move escrowed value.
    let () = validate_no_locked_outputs(state, rotxn, transaction)?;

    let swap = state
        .get_swap(rotxn, &swap_id)?
        .ok_or(Error::SwapNotFound { swap_id })?;

    if swap.l2_recipient.is_some() {
        return Err(Error::InvalidTransaction(format!(
            "Swap {} is not an open swap; its recipient was fixed at creation",
            swap_id
        )));
    }

    let height = validating_height(state, rotxn)?;

    if let Some(expires_at) = swap.expires_at_height
        && height >= expires_at
    {
        return Err(Error::InvalidTransaction(format!(
            "Swap {} expired at height {}, cannot be accepted at {}",
            swap_id, expires_at, height
        )));
    }

    let window = swap.parent_chain.accept_expiration_blocks();
    let reservation_expires_at = height.saturating_add(window);
    if let Some(swap_expires_at) = swap.expires_at_height
        && reservation_expires_at > swap_expires_at
    {
        return Err(InvalidSwapAccept::ExpiresBeforeReservation {
            reservation_expires_at,
            swap_expires_at,
            swap_id,
        }
        .into());
    }

    // The creator sets the confirmations. The other half of the window is for
    // the L1 payment to get into a block, and for the claim.
    let max_confirmations = window / 2;
    if swap.required_confirmations > max_confirmations {
        return Err(InvalidSwapAccept::TooManyConfirmations {
            max: max_confirmations,
            required: swap.required_confirmations,
            swap_id,
        }
        .into());
    }

    // First reservation wins while it is live; a lapsed one releases the swap.
    if let Some(reservation) = state.live_swap_reservation(rotxn, &swap)? {
        return Err(Error::InvalidTransaction(format!(
            "Swap {} is already reserved by {} until height {}",
            swap_id,
            reservation.claimer,
            reservation.expires_at(swap.parent_chain),
        )));
    }

    // Proof that the reserver controls the address they are reserving for:
    // spend an input owned by it. `prevalidate`/`connect` already require every
    // authorization to match its spent output's address (SwapAccept gets no
    // exemption), so this input carries a signature from that key.
    //
    // Without it, anyone could reserve every open swap for an address they do
    // not own and stall the market for free.
    if !filled_transaction
        .spent_utxos
        .iter()
        .any(|utxo| utxo.address == *l2_claimer_address)
    {
        return Err(Error::InvalidTransaction(format!(
            "SwapAccept must spend an input owned by {}, the address it reserves for",
            l2_claimer_address
        )));
    }

    Ok(())
}

/// Validate a `SwapCancel`: the creator of an open swap takes the escrow
/// back before anybody reserves or claims the swap.
///
/// The rules use only chain data, as for [`validate_swap_accept`]:
///
/// - the swap is open, not claimed, not cancelled and not expired;
/// - no reservation of the swap is live;
/// - the transaction spends each output locked to the swap, and nothing
///   locked to another swap;
/// - each of those outputs pays the creator of the swap. The authorization of
///   each input must match its address, so the creator signs the cancel.
pub fn validate_swap_cancel(
    state: &State,
    rotxn: &RoTxn,
    transaction: &Transaction,
    filled_transaction: &FilledTransaction,
) -> Result<(), Error> {
    let TxData::SwapCancel { swap_id } = &transaction.data else {
        return Err(Error::InvalidTransaction(
            "Expected SwapCancel transaction".to_string(),
        ));
    };
    let swap_id = SwapId(*swap_id);
    let swap = state
        .get_swap(rotxn, &swap_id)?
        .ok_or(Error::SwapNotFound { swap_id })?;
    if swap.l2_recipient.is_some() {
        return Err(InvalidSwapCancel::PreSpecified { swap_id }.into());
    }
    match swap.state {
        SwapState::Pending
        | SwapState::WaitingConfirmations(..)
        | SwapState::ReadyToClaim => {}
        SwapState::Completed => {
            return Err(InvalidSwapCancel::Claimed { swap_id }.into());
        }
        SwapState::Cancelled => {
            return Err(InvalidSwapCancel::AlreadyCancelled { swap_id }.into());
        }
    }
    let height = validating_height(state, rotxn)?;
    if let Some(expires_at) = swap.expires_at_height
        && height >= expires_at
    {
        return Err(InvalidSwapCancel::Expired {
            expires_at,
            swap_id,
        }
        .into());
    }
    if let Some(reservation) = state.live_swap_reservation(rotxn, &swap)? {
        return Err(InvalidSwapCancel::Reserved {
            claimer: reservation.claimer,
            swap_id,
        }
        .into());
    }
    let creator = swap
        .l2_creator_address
        .ok_or(InvalidSwapCancel::NoCreator { swap_id })?;
    let mut spent_escrow = HashSet::new();
    for (outpoint, _, spent_output) in filled_transaction.inputs() {
        let Some(locked_swap_id) =
            state.is_output_locked_to_swap(rotxn, outpoint)?
        else {
            continue;
        };
        if locked_swap_id != swap_id {
            return Err(InvalidSwapCancel::LockedToOtherSwap {
                locked_swap_id,
                outpoint: *outpoint,
            }
            .into());
        }
        if spent_output.address != creator {
            return Err(InvalidSwapCancel::EscrowNotToCreator {
                outpoint: *outpoint,
                swap_id,
            }
            .into());
        }
        spent_escrow.insert(OutPointKey::from(outpoint));
    }
    let mut locked_outputs = state
        .locked_swap_outputs
        .iter(rotxn)
        .map_err(DbError::from)?;
    while let Some((outpoint_key, locked_swap_id)) =
        locked_outputs.next().map_err(DbError::from)?
    {
        if locked_swap_id == swap_id && !spent_escrow.contains(&outpoint_key) {
            return Err(InvalidSwapCancel::EscrowNotSpent {
                outpoint: outpoint_key.into(),
                swap_id,
            }
            .into());
        }
    }
    Ok(())
}

/// Validate a SwapClaim transaction in the mempool.
///
/// The confirmations count from the `prev_main_hash` of the tip. The next block
/// has the same mainchain parent or a later one.
fn validate_swap_claim(
    state: &State,
    rotxn: &RoTxn,
    transaction: &Transaction,
) -> Result<(), Error> {
    let anchor = state
        .try_get_tip_prev_main_hash(rotxn)?
        .ok_or(Error::NoTip)?;
    validate_swap_claim_consensus(state, rotxn, transaction, anchor)
}

/// Refuse a spend of a `SwapPending` output that the chain does not carry yet.
/// The output locks to its swap only when its block connects, so
/// [`validate_no_locked_outputs`] cannot see it.
pub fn validate_unconfirmed_spend(
    outpoint: &OutPoint,
    output: &Output,
) -> Result<(), Error> {
    if output.content.is_swap_pending() {
        return Err(Error::InvalidTransaction(format!(
            "Cannot spend unconfirmed swap escrow output {outpoint}"
        )));
    }
    Ok(())
}

/// Validate that non-SwapClaim transactions don't spend locked outputs
pub fn validate_no_locked_outputs(
    state: &State,
    rotxn: &RoTxn,
    transaction: &Transaction,
) -> Result<(), Error> {
    // Skip validation for SwapClaim transactions
    if matches!(transaction.data, TxData::SwapClaim { .. }) {
        return Ok(());
    }

    // Check that no inputs are locked
    for (outpoint, _) in &transaction.inputs {
        if let Some(locked_swap_id) =
            state.is_output_locked_to_swap(rotxn, outpoint)?
        {
            return Err(Error::InvalidTransaction(format!(
                "Cannot spend locked output {} (locked to swap {})",
                outpoint, locked_swap_id
            )));
        }
    }

    Ok(())
}

/// Validate a `SwapClaim` against consensus rules.
///
/// `anchor` is the `prev_main_hash` of the L2 block. Every rule is decided from
/// the claim, the swap record and the mainchain headers, so that every node
/// gets the same result:
///
/// - the claim spends at least one output locked to its swap and nothing
///   locked to another swap;
/// - the swap record exists (fail closed on a missing or unreadable one);
/// - `proof_data` proves a parent-chain payment of at least `l1_amount` to
///   the swap's L1 recipient, in an ancestor of `anchor` at least
///   `required_confirmations` deep, with a commitment to this swap and to an
///   L2 claimer address (see [`l1_proof`]);
/// - the claim pays that claimer at least `l2_amount`.
fn validate_swap_claim_consensus(
    state: &State,
    rotxn: &RoTxn,
    transaction: &Transaction,
    anchor: bitcoin::BlockHash,
) -> Result<(), Error> {
    let TxData::SwapClaim {
        swap_id,
        l2_claimer_address,
        proof_data,
    } = &transaction.data
    else {
        return Err(Error::InvalidTransaction(
            "Expected SwapClaim transaction".to_string(),
        ));
    };
    let swap_id = SwapId(*swap_id);

    // The claim must spend at least one output locked to this swap, and must
    // not spend any output locked to a different swap.
    let mut found_locked_input = false;
    for (outpoint, _) in &transaction.inputs {
        if let Some(locked_swap_id) =
            state.is_output_locked_to_swap(rotxn, outpoint)?
        {
            if locked_swap_id != swap_id {
                return Err(Error::InvalidTransaction(format!(
                    "Input {} is locked to different swap {}",
                    outpoint, locked_swap_id
                )));
            }
            found_locked_input = true;
        }
    }
    if !found_locked_input {
        return Err(Error::InvalidTransaction(
            "SwapClaim must spend at least one output locked to the swap"
                .to_string(),
        ));
    }

    // Fail closed if the swap record cannot be read. `State::get_swap` reports a
    // corrupted record as `Ok(None)`, and skipping the payout rule in that case
    // would let the escrow be spent to anywhere — on whichever nodes happened to
    // hit the bad record, which is also how nodes would come to disagree.
    let swap = state
        .get_swap(rotxn, &swap_id)?
        .ok_or(Error::SwapNotFound { swap_id })?;

    let proof = proof_data.as_deref().ok_or(Error::MissingL1Proof)?;
    let payment = state.verify_l1_payment_proof(rotxn, proof, &swap, anchor)?;
    let expected_recipient = payment.claimer;

    if let Some(reservation) = state.live_swap_reservation(rotxn, &swap)?
        && reservation.claimer != expected_recipient
    {
        return Err(Error::SwapClaimNotReserver {
            claimer: expected_recipient,
            reserved_for: reservation.claimer,
            swap_id,
        });
    }

    if let Some(declared) = l2_claimer_address
        && *declared != expected_recipient
    {
        return Err(Error::InvalidTransaction(format!(
            "SwapClaim declares claimer {} but the L1 payment for swap {} \
             commits to {}",
            declared, swap_id, expected_recipient
        )));
    }

    let amount_to_recipient = amount_paid_to(transaction, &expected_recipient)?;
    if amount_to_recipient < swap.l2_amount {
        return Err(Error::InvalidTransaction(format!(
            "SwapClaim must pay at least {} to {}, but pays {}",
            swap.l2_amount, expected_recipient, amount_to_recipient
        )));
    }

    Ok(())
}

/// Validate swap consensus rules for a single transaction in a block.
///
/// Block validation must enforce the same swap rules as the mempool path in
/// [`State::validate_transaction`]; otherwise a miner could include a swap
/// transaction that no node would accept from the mempool, e.g. a regular
/// transaction spending a swap-locked output, or a claim that pays an address
/// other than the swap recipient. `anchor` is the block header's
/// `prev_main_hash`; see [`validate_swap_claim_consensus`].
pub fn validate_block_transaction(
    state: &State,
    rotxn: &RoTxn,
    transaction: &Transaction,
    filled_transaction: &FilledTransaction,
    anchor: bitcoin::BlockHash,
) -> Result<(), Error> {
    match &transaction.data {
        TxData::SwapCreate { .. } => {
            validate_swap_create(state, rotxn, transaction, filled_transaction)
        }
        TxData::SwapClaim { .. } => {
            validate_swap_claim_consensus(state, rotxn, transaction, anchor)
        }
        TxData::SwapAccept { .. } => {
            validate_swap_accept(state, rotxn, transaction, filled_transaction)
        }
        TxData::SwapCancel { .. } => {
            validate_swap_cancel(state, rotxn, transaction, filled_transaction)
        }
        TxData::Regular => {
            validate_no_locked_outputs(state, rotxn, transaction)
        }
    }
}

/// The swap that `transaction` reserves or cancels, if any. A body holds at
/// most one such transaction per swap.
pub fn accepted_or_cancelled_swap(transaction: &Transaction) -> Option<SwapId> {
    match &transaction.data {
        TxData::SwapAccept { swap_id, .. } | TxData::SwapCancel { swap_id } => {
            Some(SwapId(*swap_id))
        }
        TxData::Regular
        | TxData::SwapClaim { .. }
        | TxData::SwapCreate { .. } => None,
    }
}

/// Reject a body with two transactions that each accept or cancel one swap.
pub(in crate::state) fn validate_body_swap_conflicts<'a>(
    transactions: impl IntoIterator<Item = &'a Transaction>,
) -> Result<(), Error> {
    let mut swap_ids = HashSet::new();
    for swap_id in transactions
        .into_iter()
        .filter_map(accepted_or_cancelled_swap)
    {
        if !swap_ids.insert(swap_id) {
            return Err(Error::SwapAcceptedOrCancelledTwice { swap_id });
        }
    }
    Ok(())
}

/// Indices, across the block's spent outputs in body order, of each
/// `SwapPending` input that a `SwapClaim` spends. The claimer spends these
/// inputs, so the address check of their authorization does not apply.
pub(in crate::state) fn swap_claim_pending_inputs(
    filled_transactions: &[FilledTransaction],
) -> HashSet<usize> {
    let mut offset = 0usize;
    let mut res = HashSet::new();
    for filled_tx in filled_transactions {
        if matches!(filled_tx.transaction.data, TxData::SwapClaim { .. }) {
            for (i, utxo) in filled_tx.spent_utxos.iter().enumerate() {
                if utxo.content.is_swap_pending() {
                    res.insert(offset + i);
                }
            }
        }
        offset += filled_tx.spent_utxos.len();
    }
    res
}

/// Validate the swap rules of a mempool transaction
pub fn validate_mempool_transaction(
    state: &State,
    rotxn: &RoTxn,
    transaction: &Transaction,
    filled_transaction: &FilledTransaction,
) -> Result<(), Error> {
    match &transaction.data {
        TxData::SwapCreate { .. } => {
            validate_swap_create(state, rotxn, transaction, filled_transaction)
        }
        TxData::SwapClaim { .. } => {
            validate_swap_claim(state, rotxn, transaction)
        }
        TxData::SwapAccept { .. } => {
            validate_swap_accept(state, rotxn, transaction, filled_transaction)
        }
        TxData::SwapCancel { .. } => {
            validate_swap_cancel(state, rotxn, transaction, filled_transaction)
        }
        TxData::Regular => {
            validate_no_locked_outputs(state, rotxn, transaction)
        }
    }
}

/// Apply the swap data of a transaction in a block at `height`
pub(in crate::state) fn connect_block_transaction(
    state: &State,
    rwtxn: &mut RwTxn,
    filled: &FilledTransaction,
    txid: Txid,
    height: u32,
) -> Result<(), Error> {
    match &filled.transaction.data {
        TxData::SwapCreate {
            swap_id,
            parent_chain,
            l1_txid_bytes,
            required_confirmations,
            l2_recipient,
            l2_amount,
            l1_recipient_address,
            l1_amount,
        } => {
            let swap_id = SwapId(*swap_id);
            let l1_txid = SwapTxId::from_bytes(l1_txid_bytes);
            match state.get_swap(rwtxn, &swap_id) {
                Ok(Some(ref existing)) => {
                    tracing::warn!(
                        swap_id = %swap_id,
                        existing_state = ?existing.state,
                        "Swap already exists in database, will overwrite during block connection"
                    );
                }
                Ok(None) => {}
                Err(_) => {
                    tracing::warn!(
                        swap_id = %swap_id,
                        "Existing swap is corrupted, deleting before saving new one"
                    );
                    drop(state.swaps.delete(rwtxn, &swap_id));
                }
            }
            // L2 creator = first input's address (only they may cancel/delete)
            let l2_creator_address =
                filled.spent_utxos.first().map(|o| o.address);
            let swap = Swap::new(
                swap_id,
                SwapDirection::L2ToL1,
                *parent_chain,
                l1_txid,
                Some(*required_confirmations),
                *l2_recipient,
                bitcoin::Amount::from_sat(*l2_amount),
                l1_recipient_address.clone(),
                bitcoin::Amount::from_sat(*l1_amount),
                height,
                Some(height + parent_chain.default_swap_expiration_blocks()),
                l2_creator_address,
            );
            if swap.id.0 != swap_id.0 {
                return Err(Error::InvalidTransaction(
                    "Swap ID mismatch in SwapCreate".to_owned(),
                ));
            }
            // Lock only the SwapPending outputs escrowed for this swap. This
            // is exactly the set `validate_swap_create` requires to cover
            // `l2_amount`.
            for (vout, output) in filled.transaction.outputs.iter().enumerate()
            {
                if matches!(
                    output.content,
                    OutputContent::SwapPending {
                        swap_id: output_swap_id,
                        ..
                    } if output_swap_id == swap_id.0
                ) {
                    let outpoint = OutPoint::Regular {
                        txid,
                        vout: vout as u32,
                    };
                    state.lock_output_to_swap(rwtxn, &outpoint, &swap_id)?;
                }
            }
            state.save_swap(rwtxn, &swap)?;
        }
        TxData::SwapClaim {
            swap_id,
            l2_claimer_address: _,
            proof_data,
        } => {
            let swap_id = SwapId(*swap_id);
            let proof = proof_data.as_deref().ok_or(Error::MissingL1Proof)?;
            let (l1_txid, claimer) = l1_proof::payment_summary(proof)?;
            let mut swap = state
                .get_swap(rwtxn, &swap_id)?
                .ok_or(Error::SwapNotFound { swap_id })?;
            for (outpoint, _) in &filled.transaction.inputs {
                if state.is_output_locked_to_swap(rwtxn, outpoint)?
                    == Some(swap_id)
                {
                    state.unlock_output_from_swap(rwtxn, outpoint)?;
                }
            }
            swap.update_l1_txid(SwapTxId::from_bitcoin_txid(&l1_txid));
            swap.set_l2_claimer_address(claimer);
            swap.mark_completed();
            state.save_swap(rwtxn, &swap)?;
        }
        TxData::SwapAccept {
            swap_id,
            l2_claimer_address,
        } => {
            let swap_id = SwapId(*swap_id);
            // `validate_swap_accept` already checked that this swap exists,
            // is open, and is unreserved (or lapsed) at this height.
            state.reserve_swap(rwtxn, &swap_id, *l2_claimer_address, height)?;
        }
        TxData::SwapCancel { swap_id } => {
            let swap_id = SwapId(*swap_id);
            let mut swap = state
                .get_swap(rwtxn, &swap_id)?
                .ok_or(Error::SwapNotFound { swap_id })?;
            for (outpoint, _) in &filled.transaction.inputs {
                if state.is_output_locked_to_swap(rwtxn, outpoint)?
                    == Some(swap_id)
                {
                    state.unlock_output_from_swap(rwtxn, outpoint)?;
                }
            }
            swap.state = SwapState::Cancelled;
            state.save_swap(rwtxn, &swap)?;
        }
        TxData::Regular => {}
    }
    Ok(())
}

/// Revert the swap data of a transaction in the tip block
pub(in crate::state) fn disconnect_block_transaction(
    state: &State,
    rwtxn: &mut RwTxn,
    tx: &Transaction,
    txid: Txid,
) -> Result<(), Error> {
    match &tx.data {
        TxData::SwapCreate { swap_id, .. } => {
            let swap_id = SwapId(*swap_id);
            for (vout, output) in tx.outputs.iter().enumerate().rev() {
                if output.content.is_swap_pending() {
                    let outpoint = OutPoint::Regular {
                        txid,
                        vout: vout as u32,
                    };
                    if state.is_output_locked_to_swap(rwtxn, &outpoint)?
                        == Some(swap_id)
                    {
                        state.unlock_output_from_swap(rwtxn, &outpoint)?;
                    }
                }
            }
            // A reservation from a later block is gone with that block, but
            // clear it here too so no orphan entry can outlive the swap.
            state.clear_swap_reservation(rwtxn, &swap_id)?;
            state.delete_swap_unchecked(rwtxn, &swap_id)?;
        }
        TxData::SwapClaim { swap_id, .. } => {
            let swap_id = SwapId(*swap_id);
            let mut swap = state
                .get_swap(rwtxn, &swap_id)?
                .ok_or(Error::SwapNotFound { swap_id })?;
            for (outpoint, _) in tx.inputs.iter().rev() {
                if state.is_output_locked_to_swap(rwtxn, outpoint)?.is_none() {
                    state.lock_output_to_swap(rwtxn, outpoint, &swap_id)?;
                }
            }
            if matches!(swap.state, SwapState::Completed) {
                swap.state = SwapState::ReadyToClaim;
                state.save_swap(rwtxn, &swap)?;
            }
        }
        TxData::SwapAccept { swap_id, .. } => {
            let swap_id = SwapId(*swap_id);
            state.clear_swap_reservation(rwtxn, &swap_id)?;
        }
        TxData::SwapCancel { swap_id } => {
            let swap_id = SwapId(*swap_id);
            let mut swap = state
                .get_swap(rwtxn, &swap_id)?
                .ok_or(Error::SwapNotFound { swap_id })?;
            for (outpoint, _) in tx.inputs.iter().rev() {
                let spent = state
                    .stxos
                    .try_get(rwtxn, &OutPointKey::from(outpoint))?
                    .ok_or(Error::NoStxo {
                        outpoint: *outpoint,
                    })?;
                match spent.output.content {
                    OutputContent::SwapPending {
                        swap_id: escrow_swap_id,
                        ..
                    } if escrow_swap_id == swap_id.0 => {
                        state.lock_output_to_swap(rwtxn, outpoint, &swap_id)?;
                    }
                    OutputContent::SwapPending { .. }
                    | OutputContent::Value(_)
                    | OutputContent::Withdrawal { .. } => {}
                }
            }
            swap.state = SwapState::Pending;
            state.save_swap(rwtxn, &swap)?;
        }
        TxData::Regular => {}
    }
    Ok(())
}

/// Cancel each swap that expires at `block_height`, and unlock its outputs.
/// Expiry must not depend on the L1 progress in `Swap::state`, because that
/// comes from the L1 node of this node.
fn expire_swaps(
    state: &State,
    rwtxn: &mut RwTxn,
    block_height: u32,
) -> Result<(), Error> {
    // Reversal data for any swaps expired at this height, so a 2WPD disconnect
    // can restore each swap's pre-expiry state and re-lock its outputs.
    let mut expired_swap_reversals: Vec<(SwapId, SwapState, Vec<OutPoint>)> =
        Vec::new();

    for mut swap in state.load_all_swaps(rwtxn)? {
        match swap.state {
            SwapState::Pending
            | SwapState::WaitingConfirmations(..)
            | SwapState::ReadyToClaim => {}
            SwapState::Completed | SwapState::Cancelled => continue,
        }
        let Some(expires_at) = swap.expires_at_height else {
            continue;
        };
        if block_height < expires_at {
            continue;
        }

        // Unlock all outputs locked to this swap so the creator can spend them again
        let previous_state = swap.state.clone();
        let mut unlocked_outpoints: Vec<OutPoint> = Vec::new();
        let locked_outputs: Vec<(OutPointKey, SwapId)> = state
            .locked_swap_outputs
            .iter(rwtxn)
            .map_err(DbError::from)?
            .map(|(key, sid)| Ok((key, sid)))
            .collect()?;
        for (outpoint_key, locked_swap_id) in locked_outputs {
            if locked_swap_id == swap.id {
                let outpoint: OutPoint = outpoint_key.into();
                state.unlock_output_from_swap(rwtxn, &outpoint)?;
                unlocked_outpoints.push(outpoint);
            }
        }

        tracing::info!(
            swap_id = %swap.id,
            block_height = %block_height,
            expires_at = %expires_at,
            unlocked_outputs = %unlocked_outpoints.len(),
            "Swap expired, unlocking outputs and marking as cancelled"
        );
        swap.state = SwapState::Cancelled;
        state.save_swap(rwtxn, &swap)?;
        expired_swap_reversals.push((
            swap.id,
            previous_state,
            unlocked_outpoints,
        ));
    }

    // Record the expiry reversal data so a 2WPD disconnect of this block can
    // restore the pre-expiry swap/lock state (see `disconnect`).
    if !expired_swap_reversals.is_empty() {
        state
            .expired_swaps
            .put(rwtxn, &block_height, &expired_swap_reversals)
            .map_err(DbError::from)?;
    }
    Ok(())
}

/// Reverse the swap expiries that `expire_swaps` applied at
/// `block_height`: restore each swap's pre-expiry state and re-lock the
/// outputs that were unlocked.
fn disconnect_expired_swaps(
    state: &State,
    rwtxn: &mut RwTxn,
    block_height: u32,
) -> Result<(), Error> {
    let Some(expired_swap_reversals) = state
        .expired_swaps
        .try_get(rwtxn, &block_height)
        .map_err(DbError::from)?
    else {
        return Ok(());
    };
    for (swap_id, previous_state, unlocked_outpoints) in expired_swap_reversals
    {
        if let Some(mut swap) = state.get_swap(rwtxn, &swap_id)? {
            swap.state = previous_state;
            state.save_swap(rwtxn, &swap)?;
        }
        for outpoint in unlocked_outpoints {
            state.lock_output_to_swap(rwtxn, &outpoint, &swap_id)?;
        }
    }
    state
        .expired_swaps
        .delete(rwtxn, &block_height)
        .map_err(DbError::from)?;
    Ok(())
}

impl State {
    /// Expire old swaps.
    /// MUST be applied AFTER `connect_header`, and BEFORE withdrawal bundle
    /// construction.
    pub fn connect_swaps(&self, rwtxn: &mut RwTxn) -> Result<(), Error> {
        let block_height = self.try_get_height(rwtxn)?.ok_or(Error::NoTip)?;
        expire_swaps(self, rwtxn, block_height)
    }

    /// Undo [`Self::connect_swaps`] for the tip.
    /// MUST be applied AFTER undoing withdrawal bundle construction, and
    /// BEFORE disconnecting the block's transactions.
    pub fn disconnect_swaps(&self, rwtxn: &mut RwTxn) -> Result<(), Error> {
        let block_height = self.try_get_height(rwtxn)?.ok_or(Error::NoTip)?;
        disconnect_expired_swaps(self, rwtxn, block_height)
    }

    // Swap persistence methods
    pub fn save_swap(
        &self,
        rwtxn: &mut RwTxn,
        swap: &Swap,
    ) -> Result<(), Error> {
        tracing::debug!(
            swap_id = %swap.id,
            state = ?swap.state,
            "Saving swap to database"
        );

        // Always delete any existing swap first (even if corrupted)
        // This ensures we start with a clean slate and prevents issues with corrupted data
        // The delete operation works on keys only, so it works even if the value is corrupted
        match self.swaps.delete(rwtxn, &swap.id) {
            Ok(true) => {
                tracing::debug!(
                    swap_id = %swap.id,
                    "Deleted existing swap entry before saving new one"
                );
            }
            Ok(false) => {
                // Entry didn't exist, which is fine for new swaps
                tracing::debug!(
                    swap_id = %swap.id,
                    "No existing swap to delete, continuing with save"
                );
            }
            Err(e) => {
                // Deletion failed for some reason, but we'll continue anyway
                // The put() operation should overwrite anyway
                tracing::warn!(
                    swap_id = %swap.id,
                    error = %e,
                    "Failed to delete existing swap, but continuing with save (put should overwrite)"
                );
            }
        }

        // Verify we can serialize and deserialize the swap before saving to catch issues early
        // This helps catch serialization issues before saving to the database
        // Note: This uses bincode directly, while heed uses SerdeBincode which may have different config
        // But if basic bincode serialization fails, SerdeBincode will also fail
        match bincode::serialize(swap) {
            Ok(bytes) => {
                // Try to deserialize it immediately to verify roundtrip works
                match bincode::deserialize::<Swap>(&bytes) {
                    Ok(_) => {
                        tracing::debug!(
                            swap_id = %swap.id,
                            serialized_size = bytes.len(),
                            "Successfully serialized and deserialized swap with bincode for verification"
                        );
                    }
                    Err(e) => {
                        tracing::error!(
                            swap_id = %swap.id,
                            error = %e,
                            "Failed to deserialize swap after serialization - this indicates a serialization bug. Swap will not be saved."
                        );
                        return Err(Error::InvalidTransaction(format!(
                            "Swap {} cannot be serialized/deserialized correctly - serialization bug: {}",
                            swap.id, e
                        )));
                    }
                }
            }
            Err(e) => {
                tracing::error!(
                    swap_id = %swap.id,
                    error = %e,
                    "Failed to serialize swap with bincode - this indicates a serialization bug. Swap will not be saved."
                );
                return Err(Error::InvalidTransaction(format!(
                    "Swap {} cannot be serialized - serialization bug: {}",
                    swap.id, e
                )));
            }
        }

        // Save to main swaps database
        // Log swap details before saving to help diagnose serialization issues
        tracing::debug!(
            swap_id = %swap.id,
            direction = ?swap.direction,
            parent_chain = ?swap.parent_chain,
            state = ?swap.state,
            l1_txid = ?swap.l1_txid,
            "Saving swap to database"
        );

        self.swaps.put(rwtxn, &swap.id, swap).map_err(|e| {
            tracing::error!(
                swap_id = %swap.id,
                error = %e,
                "Failed to save swap to database"
            );
            DbError::from(e)
        })?;

        // Verify we can read it back immediately to catch serialization issues
        // This checks if heed::SerdeBincode serialization matches our expectations
        let test_serialized = match bincode::serialize(swap) {
            Ok(bytes) => {
                tracing::debug!(
                    swap_id = %swap.id,
                    serialized_size = bytes.len(),
                    "Successfully serialized swap with bincode for verification"
                );
                Some(bytes)
            }
            Err(e) => {
                tracing::error!(
                    swap_id = %swap.id,
                    error = %e,
                    "Failed to serialize swap with bincode - this indicates a serialization bug"
                );
                None
            }
        };

        // Now try to read it back from the database
        match self.swaps.try_get(rwtxn, &swap.id) {
            Ok(Some(read_swap)) => {
                // Verify the read swap matches what we saved
                if read_swap.id != swap.id {
                    tracing::error!(
                        swap_id = %swap.id,
                        read_swap_id = %read_swap.id,
                        "Swap ID mismatch after read - database corruption?"
                    );
                } else {
                    tracing::debug!(
                        swap_id = %swap.id,
                        "Successfully verified swap can be read back after saving"
                    );
                }
            }
            Ok(None) => {
                tracing::warn!(
                    swap_id = %swap.id,
                    "Swap was saved but cannot be read back immediately - possible serialization issue"
                );
                // Try to deserialize our test serialization to see if that works
                if let Some(test_bytes) = &test_serialized {
                    match bincode::deserialize::<Swap>(test_bytes) {
                        Ok(_) => {
                            tracing::warn!(
                                swap_id = %swap.id,
                                "Test serialization/deserialization works, but database read fails - possible database corruption"
                            );
                        }
                        Err(e) => {
                            tracing::error!(
                                swap_id = %swap.id,
                                error = %e,
                                "Test serialization/deserialization also fails - this confirms a serialization bug"
                            );
                        }
                    }
                }
            }
            Err(e) => {
                // Log the full error chain to help diagnose the issue
                let err_str = format!("{e:#}");
                let err_debug = format!("{e:?}");

                // Check if it's the InvalidTagEncoding error
                let is_invalid_tag = err_str.contains("InvalidTagEncoding")
                    || err_debug.contains("InvalidTagEncoding");

                // Try to get more information about what was actually written
                tracing::error!(
                    swap_id = %swap.id,
                    error = %e,
                    error_display = %err_str,
                    error_debug = ?e,
                    error_chain = %err_debug,
                    is_invalid_tag_encoding = is_invalid_tag,
                    direction = ?swap.direction,
                    parent_chain = ?swap.parent_chain,
                    state = ?swap.state,
                    l1_txid = ?swap.l1_txid,
                    l1_recipient_address = ?swap.l1_recipient_address,
                    l1_claimer_address = ?swap.l1_claimer_address,
                    "Failed to read back swap after saving - serialization/deserialization mismatch. This indicates the swap was saved in an invalid format."
                );

                // If we have test serialization, try to deserialize it to see if the issue is with the database or the serialization itself
                if let Some(test_bytes) = &test_serialized {
                    match bincode::deserialize::<Swap>(test_bytes) {
                        Ok(_) => {
                            tracing::error!(
                                swap_id = %swap.id,
                                "Test serialization/deserialization works, but database read fails - possible database corruption or encoding mismatch"
                            );
                        }
                        Err(deser_err) => {
                            tracing::error!(
                                swap_id = %swap.id,
                                deserialization_error = %deser_err,
                                "Test serialization/deserialization also fails - this confirms a serialization bug in the Swap struct"
                            );
                        }
                    }
                }

                // This is a critical error - the swap was saved but can't be read back
                // Delete it to prevent further issues and avoid crashing the net task
                tracing::warn!(
                    swap_id = %swap.id,
                    "Deleting corrupted swap that was just saved to prevent further errors"
                );
                drop(self.swaps.delete(rwtxn, &swap.id));

                // Return error but don't crash - let the caller handle it
                return Err(Error::InvalidTransaction(format!(
                    "Swap {} was saved but cannot be deserialized - serialization format error: {}. This is likely a bug in the serialization code.",
                    swap.id, err_str
                )));
            }
        }

        // Update swaps_by_l1_txid index
        let l1_txid_key = (swap.parent_chain, swap.l1_txid.clone());
        self.swaps_by_l1_txid
            .put(rwtxn, &l1_txid_key, &swap.id)
            .map_err(DbError::from)?;

        // Update swaps_by_recipient index (only for pre-specified swaps)
        if let Some(recipient) = swap.l2_recipient {
            let mut recipient_swaps = self
                .swaps_by_recipient
                .try_get(rwtxn, &recipient)
                .map_err(DbError::from)?
                .unwrap_or_default();
            if !recipient_swaps.contains(&swap.id) {
                recipient_swaps.push(swap.id);
                self.swaps_by_recipient
                    .put(rwtxn, &recipient, &recipient_swaps)
                    .map_err(DbError::from)?;
            }
        }

        Ok(())
    }

    /// Only the swap creator may delete; pass `creator` from wallet (None = deny for old records).
    /// Delete swap without creator or state check. For internal use only
    /// (e.g. block rollback), where reversing a swap's creating block must
    /// always succeed regardless of any local L1-observation state advance.
    pub fn delete_swap_unchecked(
        &self,
        rwtxn: &mut RwTxn,
        swap_id: &SwapId,
    ) -> Result<(), Error> {
        if let Some(swap) = self.get_swap(rwtxn, swap_id)? {
            // Delete from swaps_by_l1_txid
            let l1_txid_key = (swap.parent_chain, swap.l1_txid.clone());
            self.swaps_by_l1_txid
                .delete(rwtxn, &l1_txid_key)
                .map_err(DbError::from)?;

            // Update swaps_by_recipient index (only for pre-specified swaps)
            if let Some(recipient) = swap.l2_recipient
                && let Some(mut recipient_swaps) = self
                    .swaps_by_recipient
                    .try_get(rwtxn, &recipient)
                    .map_err(DbError::from)?
            {
                recipient_swaps.retain(|id| *id != swap.id);
                if recipient_swaps.is_empty() {
                    self.swaps_by_recipient
                        .delete(rwtxn, &recipient)
                        .map_err(DbError::from)?;
                } else {
                    self.swaps_by_recipient
                        .put(rwtxn, &recipient, &recipient_swaps)
                        .map_err(DbError::from)?;
                }
            }
        } else {
            // Swap not found or corrupted - log warning but still try to delete
            tracing::warn!(
                swap_id = %swap_id,
                "Swap not found or corrupted when deleting, attempting to delete from database and unlock outputs"
            );

            // Even if swap is corrupted, unlock all outputs locked to it
            self.unlock_all_outputs_for_swap(rwtxn, swap_id)?;
        }

        // Delete from main swaps database (even if swap was corrupted/unreadable)
        self.swaps.delete(rwtxn, swap_id).map_err(DbError::from)?;

        Ok(())
    }

    /// Unlock all outputs locked to a specific swap
    /// This is useful when a swap is corrupted and can't be read normally
    pub fn unlock_all_outputs_for_swap(
        &self,
        rwtxn: &mut RwTxn,
        swap_id: &SwapId,
    ) -> Result<u32, Error> {
        let mut unlocked_count = 0;
        let locked_outputs: Vec<(OutPointKey, SwapId)> = self
            .locked_swap_outputs
            .iter(rwtxn)
            .map_err(DbError::from)?
            .map(|(key, locked_swap_id)| Ok((key, locked_swap_id)))
            .collect()?;

        for (outpoint_key, locked_swap_id) in locked_outputs {
            if locked_swap_id == *swap_id {
                let outpoint: OutPoint = outpoint_key.into();
                self.unlock_output_from_swap(rwtxn, &outpoint)?;
                unlocked_count += 1;
            }
        }

        if unlocked_count > 0 {
            tracing::info!(
                swap_id = %swap_id,
                unlocked_outputs = unlocked_count,
                "Unlocked {} outputs for swap",
                unlocked_count
            );
        }

        Ok(unlocked_count)
    }

    /// Find and clean up orphaned locks (outputs locked to swaps that don't exist or are corrupted)
    /// Returns the number of orphaned locks cleaned up
    pub fn cleanup_orphaned_locks(
        &self,
        rwtxn: &mut RwTxn,
    ) -> Result<u32, Error> {
        let mut cleaned_count = 0;
        let locked_outputs: Vec<(OutPointKey, SwapId)> = self
            .locked_swap_outputs
            .iter(rwtxn)
            .map_err(DbError::from)?
            .map(|(key, swap_id)| Ok((key, swap_id)))
            .collect()?;

        for (outpoint_key, swap_id) in locked_outputs {
            // Check if swap exists and can be deserialized
            match self.get_swap(rwtxn, &swap_id) {
                Ok(Some(_)) => {
                    // Swap exists and is valid, keep the lock
                    continue;
                }
                Ok(None) => {
                    // Swap doesn't exist - orphaned lock
                    let outpoint: OutPoint = outpoint_key.into();
                    tracing::warn!(
                        swap_id = %swap_id,
                        outpoint = ?outpoint,
                        "Found orphaned lock: output locked to non-existent swap, unlocking"
                    );
                    self.unlock_output_from_swap(rwtxn, &outpoint)?;
                    cleaned_count += 1;
                }
                Err(err) => {
                    // Check if it's a deserialization error (corrupted swap)
                    let err_str = format!("{err:#}");
                    let err_debug = format!("{err:?}");
                    let is_deserialization_error = err_str.contains("Decoding")
                        || err_str.contains("InvalidTagEncoding")
                        || err_str.contains("deserialize")
                        || err_str.contains("bincode")
                        || err_str.contains("Borsh")
                        || err_debug.contains("Decoding")
                        || err_debug.contains("InvalidTagEncoding")
                        || err_debug.contains("deserialize");

                    if is_deserialization_error {
                        // Swap is corrupted - orphaned lock
                        let outpoint: OutPoint = outpoint_key.into();
                        tracing::warn!(
                            swap_id = %swap_id,
                            outpoint = ?outpoint,
                            error = %err,
                            "Found orphaned lock: output locked to corrupted swap, unlocking"
                        );
                        self.unlock_output_from_swap(rwtxn, &outpoint)?;
                        cleaned_count += 1;
                    } else {
                        // Other database error - log but don't unlock (might be transient)
                        tracing::error!(
                            swap_id = %swap_id,
                            error = %err,
                            "Error checking swap for orphaned lock cleanup, skipping"
                        );
                    }
                }
            }
        }

        if cleaned_count > 0 {
            tracing::info!(
                cleaned_orphaned_locks = cleaned_count,
                "Cleaned up {} orphaned locks",
                cleaned_count
            );
        } else {
            tracing::debug!("No orphaned locks found");
        }

        Ok(cleaned_count)
    }

    pub fn get_swap(
        &self,
        rotxn: &RoTxn,
        swap_id: &SwapId,
    ) -> Result<Option<Swap>, Error> {
        match self.swaps.try_get(rotxn, swap_id) {
            Ok(swap) => Ok(swap),
            Err(err) => {
                // If deserialization fails (corrupted data), log warning and return None
                // This allows the system to continue working even with corrupted swap entries
                let err_str = format!("{err:#}");
                let err_debug = format!("{err:?}");
                let is_deserialization_error = err_str.contains("Decoding")
                    || err_str.contains("InvalidTagEncoding")
                    || err_str.contains("deserialize")
                    || err_str.contains("bincode")
                    || err_str.contains("Borsh")
                    || err_debug.contains("Decoding")
                    || err_debug.contains("InvalidTagEncoding")
                    || err_debug.contains("deserialize");

                if is_deserialization_error {
                    // Log the full error chain to help diagnose the issue
                    let error_chain = format!("{:?}", err);
                    tracing::warn!(
                        swap_id = %swap_id,
                        error = %err,
                        error_debug = ?err,
                        error_display = %err_str,
                        error_chain = %error_chain,
                        "Failed to deserialize swap from database (corrupted data), treating as non-existent"
                    );
                    Ok(None)
                } else {
                    // For other errors, log with more context and propagate them
                    tracing::error!(
                        swap_id = %swap_id,
                        error = %err,
                        error_debug = ?err,
                        error_display = %err_str,
                        "Database error when getting swap (not a deserialization error)"
                    );
                    Err(err.into())
                }
            }
        }
    }

    pub fn get_swap_by_l1_txid(
        &self,
        rotxn: &RoTxn,
        parent_chain: &ParentChainType,
        l1_txid: &SwapTxId,
    ) -> Result<Option<Swap>, Error> {
        let l1_txid_key = (*parent_chain, l1_txid.clone());
        if let Some(swap_id) =
            self.swaps_by_l1_txid.try_get(rotxn, &l1_txid_key)?
        {
            // Use get_swap which handles deserialization errors gracefully
            self.get_swap(rotxn, &swap_id)
        } else {
            Ok(None)
        }
    }

    pub fn get_swaps_by_recipient(
        &self,
        rotxn: &RoTxn,
        recipient: &Address,
    ) -> Result<Vec<Swap>, Error> {
        if let Some(swap_ids) =
            self.swaps_by_recipient.try_get(rotxn, recipient)?
        {
            let mut swaps = Vec::new();
            for swap_id in swap_ids {
                // Use get_swap which handles deserialization errors gracefully
                if let Some(swap) = self.get_swap(rotxn, &swap_id)? {
                    swaps.push(swap);
                }
            }
            Ok(swaps)
        } else {
            Ok(Vec::new())
        }
    }

    pub fn load_all_swaps(&self, rotxn: &RoTxn) -> Result<Vec<Swap>, Error> {
        let mut swaps = Vec::new();
        let mut iter = self.swaps.iter(rotxn)?;
        let mut processed_count = 0;
        let mut corrupted_count = 0;
        let mut consecutive_errors = 0;
        const MAX_CONSECUTIVE_ERRORS: u32 = 10;

        // Try to get all swap IDs first, then try to load each one individually
        // This helps us identify which specific swaps are corrupted
        let mut all_swap_ids = Vec::new();
        loop {
            match iter.next() {
                Ok(Some((swap_id, _swap))) => {
                    // Successfully deserialized - add to both lists
                    all_swap_ids.push(swap_id);
                    swaps.push(_swap);
                    processed_count += 1;
                    consecutive_errors = 0;
                }
                Ok(None) => {
                    // End of iterator
                    break;
                }
                Err(err) => {
                    // Can't deserialize during iteration - try to get the key anyway
                    corrupted_count += 1;
                    consecutive_errors += 1;
                    let err_str = format!("{err:#}");
                    tracing::warn!(
                        error = %err,
                        error_debug = ?err,
                        error_display = %err_str,
                        processed_count = processed_count,
                        corrupted_count = corrupted_count,
                        consecutive_errors = consecutive_errors,
                        loaded_swaps = swaps.len(),
                        "Failed to deserialize swap from database during iteration at position {}. Will try to identify corrupted swap by scanning all swap IDs.",
                        processed_count
                    );

                    // If we have too many consecutive errors, try a different approach
                    if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                        tracing::warn!(
                            total_swaps_loaded = swaps.len(),
                            corrupted_swaps_skipped = corrupted_count,
                            consecutive_errors = consecutive_errors,
                            "Too many consecutive errors during swap iteration. Switching to individual swap ID lookup method."
                        );
                        // Break out and try loading by individual IDs
                        break;
                    }

                    // Try to continue - if iterator is stuck, we'll break out above
                    continue;
                }
            }
        }

        // If we had errors, try to load swaps individually by getting all keys first
        // This is slower but can help identify which swaps are corrupted
        if corrupted_count > 0 || consecutive_errors > 0 {
            tracing::info!(
                "Attempting to load swaps individually to identify corrupted entries"
            );
            // Get all swap IDs by trying to iterate keys only
            // Note: This might not work if the key itself is corrupted, but it's worth trying
            let mut key_iter = self.swaps.iter(rotxn)?;
            let mut individual_loaded = 0;
            loop {
                match key_iter.next() {
                    Ok(Some((swap_id, _))) => {
                        // Try to load this swap individually
                        match self.get_swap(rotxn, &swap_id) {
                            Ok(Some(swap)) => {
                                // Only add if not already in the list
                                if !swaps.iter().any(|s| s.id == swap_id) {
                                    swaps.push(swap);
                                    individual_loaded += 1;
                                }
                            }
                            Ok(None) => {
                                // Swap doesn't exist or is corrupted - already logged by get_swap
                            }
                            Err(e) => {
                                tracing::debug!(
                                    swap_id = %swap_id,
                                    error = %e,
                                    "Error loading individual swap"
                                );
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(_) => {
                        // Can't even iterate keys - give up
                        break;
                    }
                }
            }
            if individual_loaded > 0 {
                tracing::info!(
                    individually_loaded = individual_loaded,
                    "Loaded {individual_loaded} additional swaps using individual lookup"
                );
            }
        }

        if corrupted_count > 0 {
            tracing::warn!(
                total_swaps_loaded = swaps.len(),
                corrupted_swaps_skipped = corrupted_count,
                "Completed loading swaps: {} loaded, {} corrupted swaps skipped",
                swaps.len(),
                corrupted_count
            );
        }

        Ok(swaps)
    }

    /// Check if a specific swap is corrupted (cannot be deserialized)
    /// Returns Ok(true) if corrupted, Ok(false) if valid, Err if there's a database error
    pub fn check_swap_corrupted(
        &self,
        rotxn: &RoTxn,
        swap_id: &SwapId,
    ) -> Result<bool, Error> {
        match self.swaps.try_get(rotxn, swap_id) {
            Ok(Some(_)) => Ok(false), // Swap exists and can be deserialized
            Ok(None) => Ok(false), // Swap doesn't exist (not corrupted, just missing)
            Err(err) => {
                // Check if it's a deserialization error
                let err_str = format!("{err:#}");
                let err_debug = format!("{err:?}");
                let is_deserialization_error = err_str.contains("Decoding")
                    || err_str.contains("InvalidTagEncoding")
                    || err_str.contains("deserialize")
                    || err_str.contains("bincode")
                    || err_str.contains("Borsh")
                    || err_debug.contains("Decoding")
                    || err_debug.contains("InvalidTagEncoding")
                    || err_debug.contains("deserialize");

                if is_deserialization_error {
                    Ok(true) // Swap exists but is corrupted
                } else {
                    // Other database error
                    Err(err.into())
                }
            }
        }
    }

    /// Delete all corrupted swaps from the database
    /// This is useful for cleaning up corrupted data that prevents normal operation
    /// Returns the number of corrupted swaps deleted
    pub fn cleanup_corrupted_swaps(
        &self,
        rwtxn: &mut RwTxn,
    ) -> Result<u32, Error> {
        // First, find all corrupted swaps using a read transaction
        // We need to do this in two steps because we can't mutate while iterating
        let corrupted_swaps = {
            // Create a read-only transaction for finding corrupted swaps
            let rotxn = rwtxn as &RoTxn;
            self.find_corrupted_swaps(rotxn)?
        };

        let mut deleted_count = 0;
        for swap_id in &corrupted_swaps {
            tracing::warn!(
                swap_id = %swap_id,
                "Deleting corrupted swap"
            );
            // Delete directly from database (bypassing get_swap which would fail)
            drop(self.swaps.delete(rwtxn, swap_id));
            deleted_count += 1;
        }

        if deleted_count > 0 {
            tracing::info!(
                deleted_count = deleted_count,
                "Cleaned up {} corrupted swaps from database",
                deleted_count
            );
        }

        Ok(deleted_count)
    }

    /// Find all corrupted swaps by attempting to load each swap individually
    /// This is more thorough than load_all_swaps but slower
    /// Returns a list of swap_ids that are corrupted
    pub fn find_corrupted_swaps(
        &self,
        rotxn: &RoTxn,
    ) -> Result<Vec<SwapId>, Error> {
        let mut corrupted_swaps = Vec::new();
        let mut iter = self.swaps.iter(rotxn)?;
        let mut total_checked = 0;
        let mut total_valid = 0;

        loop {
            match iter.next() {
                Ok(Some((_swap_id, _swap))) => {
                    total_checked += 1;
                    total_valid += 1;
                    // Swap loaded successfully, not corrupted
                }
                Ok(None) => {
                    // End of iterator
                    break;
                }
                Err(err) => {
                    // This is tricky - we can't get the swap_id from the error
                    // But we can try to identify it by attempting to load swaps individually
                    // For now, we'll log the error and try to continue
                    total_checked += 1;
                    let err_str = format!("{err:#}");
                    tracing::warn!(
                        error = %err,
                        error_debug = ?err,
                        error_display = %err_str,
                        total_checked = total_checked,
                        "Encountered error during iteration, will attempt to identify corrupted swap"
                    );
                    // We can't identify the swap_id from the iterator error
                    // The caller should use find_corrupted_swaps_by_scanning for a more thorough check
                }
            }
        }

        // Now try a different approach: iterate through all swaps and try to load each one
        // This is slower but can identify which specific swaps are corrupted
        tracing::info!(
            total_checked = total_checked,
            total_valid = total_valid,
            "Completed initial scan. Starting detailed scan to identify corrupted swaps..."
        );

        // Re-iterate and try to get each swap individually
        let mut detailed_iter = self.swaps.iter(rotxn)?;
        loop {
            match detailed_iter.next() {
                Ok(Some((swap_id, _))) => {
                    // Try to get the swap again to see if it's corrupted
                    match self.check_swap_corrupted(rotxn, &swap_id) {
                        Ok(true) => {
                            tracing::warn!(
                                swap_id = %swap_id,
                                "Found corrupted swap"
                            );
                            corrupted_swaps.push(swap_id);
                        }
                        Ok(false) => {
                            // Valid swap
                        }
                        Err(e) => {
                            tracing::error!(
                                swap_id = %swap_id,
                                error = %e,
                                "Error checking if swap is corrupted"
                            );
                        }
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    // Can't get swap_id from iterator error, skip
                    let err_str = format!("{err:#}");
                    tracing::warn!(
                        error = %err,
                        error_display = %err_str,
                        "Skipping entry that cannot be iterated"
                    );
                    // Try to continue - if iterator is broken, we'll hit this repeatedly
                    // and eventually break out
                    continue;
                }
            }
        }

        if !corrupted_swaps.is_empty() {
            tracing::warn!(
                corrupted_count = corrupted_swaps.len(),
                corrupted_swap_ids = ?corrupted_swaps.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
                "Found {} corrupted swaps in database",
                corrupted_swaps.len()
            );
        } else {
            tracing::info!("No corrupted swaps found in database");
        }

        Ok(corrupted_swaps)
    }

    /// Get diagnostic information about a swap entry
    /// Returns information about whether the swap exists, is corrupted, or has other issues
    pub fn diagnose_swap(
        &self,
        rotxn: &RoTxn,
        swap_id: &SwapId,
    ) -> Result<SwapDiagnostic, Error> {
        // Check if swap exists in database (even if corrupted)
        let exists_in_db = self.swaps.try_get(rotxn, swap_id);

        match exists_in_db {
            Ok(Some(swap)) => {
                // Swap exists and can be deserialized
                Ok(SwapDiagnostic {
                    swap_id: *swap_id,
                    exists: true,
                    corrupted: false,
                    can_deserialize: true,
                    swap: Some(swap),
                    error: None,
                })
            }
            Ok(None) => {
                // Swap doesn't exist
                Ok(SwapDiagnostic {
                    swap_id: *swap_id,
                    exists: false,
                    corrupted: false,
                    can_deserialize: false,
                    swap: None,
                    error: None,
                })
            }
            Err(err) => {
                let err_str = format!("{err:#}");
                let err_debug = format!("{err:?}");
                let is_deserialization_error = err_str.contains("Decoding")
                    || err_str.contains("InvalidTagEncoding")
                    || err_str.contains("deserialize")
                    || err_str.contains("bincode")
                    || err_str.contains("Borsh")
                    || err_debug.contains("Decoding")
                    || err_debug.contains("InvalidTagEncoding")
                    || err_debug.contains("deserialize");

                Ok(SwapDiagnostic {
                    swap_id: *swap_id,
                    exists: true, // Entry exists but can't be deserialized
                    corrupted: is_deserialization_error,
                    can_deserialize: false,
                    swap: None,
                    error: Some(format!("{}", err)),
                })
            }
        }
    }

    // Output locking methods
    pub fn lock_output_to_swap(
        &self,
        rwtxn: &mut RwTxn,
        outpoint: &OutPoint,
        swap_id: &SwapId,
    ) -> Result<(), Error> {
        let key = OutPointKey::from(outpoint);
        self.locked_swap_outputs
            .put(rwtxn, &key, swap_id)
            .map_err(DbError::from)?;
        Ok(())
    }

    pub fn unlock_output_from_swap(
        &self,
        rwtxn: &mut RwTxn,
        outpoint: &OutPoint,
    ) -> Result<(), Error> {
        let key = OutPointKey::from(outpoint);
        self.locked_swap_outputs
            .delete(rwtxn, &key)
            .map_err(DbError::from)?;
        Ok(())
    }

    pub fn is_output_locked_to_swap(
        &self,
        rotxn: &RoTxn,
        outpoint: &OutPoint,
    ) -> Result<Option<SwapId>, Error> {
        let key = OutPointKey::from(outpoint);
        let swap_id = self.locked_swap_outputs.try_get(rotxn, &key)?;
        Ok(swap_id)
    }

    /// The outputs that are locked to a swap
    pub fn swap_locked_outputs(
        &self,
        rotxn: &RoTxn,
        swap_id: SwapId,
    ) -> Result<Vec<OutPoint>, Error> {
        let outpoints = self
            .locked_swap_outputs
            .iter(rotxn)
            .map_err(DbError::from)?
            .filter_map(|(outpoint_key, locked_swap_id)| {
                Ok((locked_swap_id == swap_id).then(|| outpoint_key.into()))
            })
            .collect()
            .map_err(DbError::from)?;
        Ok(outpoints)
    }

    /// Read the on-chain reservation for a swap, if any.
    pub fn get_swap_reservation(
        &self,
        rotxn: &RoTxn,
        swap_id: &SwapId,
    ) -> Result<Option<SwapReservation>, Error> {
        Ok(self.swap_reservations.try_get(rotxn, swap_id)?)
    }

    /// The reservation of `swap` that is live in the next block, if any
    pub fn live_swap_reservation(
        &self,
        rotxn: &RoTxn,
        swap: &Swap,
    ) -> Result<Option<SwapReservation>, Error> {
        let height = validating_height(self, rotxn)?;
        let reservation =
            self.get_swap_reservation(rotxn, &swap.id)?
                .filter(|reservation| {
                    reservation.is_live_at(swap.parent_chain, height)
                });
        Ok(reservation)
    }

    /// Record a reservation. Called only from block connect / reconstruction.
    pub fn reserve_swap(
        &self,
        rwtxn: &mut RwTxn,
        swap_id: &SwapId,
        claimer: Address,
        accepted_at_height: u32,
    ) -> Result<(), Error> {
        let reservation = SwapReservation {
            claimer,
            accepted_at_height,
        };
        self.swap_reservations
            .put(rwtxn, swap_id, &reservation)
            .map_err(DbError::from)?;
        Ok(())
    }

    /// Drop a reservation. Called only from block disconnect, and when a swap
    /// is removed.
    ///
    /// A reservation that had already lapsed is indistinguishable from none —
    /// both permit a new accept and neither permits a claim — so clearing is a
    /// correct reversal whether or not one was live.
    pub fn clear_swap_reservation(
        &self,
        rwtxn: &mut RwTxn,
        swap_id: &SwapId,
    ) -> Result<(), Error> {
        let _: bool = self
            .swap_reservations
            .delete(rwtxn, swap_id)
            .map_err(DbError::from)?;
        Ok(())
    }

    /// Update swap L1 transaction ID and state
    /// Called when a coinshift transaction is detected on L1
    /// For open swaps, l1_claimer_address should be the address of the person who sent the L1 transaction;
    /// l2_claimer_address is the L2 address the filler declared (claim only valid for this address).
    /// block_hash and block_height are the sidechain block where this update occurs
    #[allow(clippy::too_many_arguments)]
    pub fn update_swap_l1_txid(
        &self,
        rwtxn: &mut RwTxn,
        swap_id: &SwapId,
        l1_txid: SwapTxId,
        confirmations: u32,
        l1_claimer_address: Option<String>, // For open swaps
        l2_claimer_address: Option<Address>, // For open swaps: claim only valid for this L2 address
        block_hash: BlockHash,
        block_height: u32,
    ) -> Result<(), Error> {
        let mut swap = self
            .get_swap(rwtxn, swap_id)?
            .ok_or_else(|| Error::SwapNotFound { swap_id: *swap_id })?;

        // Only Pending swaps can be filled (L1 tx set). Reject once already filled or waiting confirmations.
        if !matches!(swap.state, SwapState::Pending) {
            return Err(Error::InvalidTransaction(format!(
                "Swap {} cannot be updated (state: {:?}). Only Pending swaps can be filled with an L1 transaction.",
                swap_id, swap.state
            )));
        }

        // Only accept confirmed L1 transactions
        if confirmations == 0 {
            return Err(Error::InvalidTransaction(format!(
                "Swap {}: L1 tx confirmations must be > 0 (got 0); only confirmed transactions are accepted",
                swap_id
            )));
        }

        // Reject L1 transactions that are too old — prevents using ancient, unrelated
        // transactions that happen to match the swap's address and amount
        let max_age = swap.parent_chain.max_l1_tx_age_blocks();
        if confirmations > max_age {
            return Err(Error::InvalidTransaction(format!(
                "Swap {}: L1 tx is too old ({} confirmations exceeds max age of {} blocks for {:?})",
                swap_id, confirmations, max_age, swap.parent_chain
            )));
        }

        // L1 transaction uniqueness: do not allow an L1 tx already used by another swap
        if let Some(existing) =
            self.get_swap_by_l1_txid(rwtxn, &swap.parent_chain, &l1_txid)?
            && existing.id != *swap_id
        {
            return Err(Error::L1TxidAlreadyUsed {
                swap_id: *swap_id,
                existing_swap_id: existing.id,
            });
        }

        // Save the old l1_txid BEFORE updating the swap (needed for index deletion)
        let old_l1_txid = swap.l1_txid.clone();

        // Update L1 txid and claimer address (for open swaps)
        if let Some(claimer_addr) = l1_claimer_address {
            swap.update_l1_transaction(l1_txid.clone(), claimer_addr);
        } else {
            swap.update_l1_txid(l1_txid.clone());
        }

        // Store L2 claimer address when provided (open swaps: claim only valid for this address)
        if let Some(l2_addr) = l2_claimer_address {
            swap.set_l2_claimer_address(l2_addr);
        }

        // Save the sidechain block reference where this validation occurred
        swap.set_l1_txid_validation_block(block_hash, block_height);

        // Update state based on confirmations
        if confirmations >= swap.required_confirmations {
            swap.state = SwapState::ReadyToClaim;
        } else {
            swap.state = SwapState::WaitingConfirmations(
                confirmations,
                swap.required_confirmations,
            );
        }

        // Update indexes - use the old_l1_txid we saved before updating
        let old_l1_txid_key = (swap.parent_chain, old_l1_txid);
        self.swaps_by_l1_txid
            .delete(rwtxn, &old_l1_txid_key)
            .map_err(DbError::from)?;

        let new_l1_txid_key = (swap.parent_chain, l1_txid);
        self.swaps_by_l1_txid
            .put(rwtxn, &new_l1_txid_key, swap_id)
            .map_err(DbError::from)?;

        // Save updated swap
        self.save_swap(rwtxn, &swap)?;

        Ok(())
    }

    /// Forget the L1 payment that this node recorded for a swap, so that
    /// [`State::update_swap_l1_txid`] can record another one
    pub(crate) fn reset_swap_l1_payment(
        &self,
        rwtxn: &mut RwTxn,
        swap: &Swap,
    ) -> Result<(), Error> {
        let mut swap = swap.clone();
        swap.state = SwapState::Pending;
        self.save_swap(rwtxn, &swap)
    }

    /// Update confirmation count for a swap already in WaitingConfirmations.
    /// Only allowed when state is WaitingConfirmations; transitions to ReadyToClaim when confirmations >= required.
    pub fn update_swap_confirmations(
        &self,
        rwtxn: &mut RwTxn,
        swap_id: &SwapId,
        new_confirmations: u32,
        block_hash: BlockHash,
        block_height: u32,
    ) -> Result<(), Error> {
        let mut swap = self
            .get_swap(rwtxn, swap_id)?
            .ok_or_else(|| Error::SwapNotFound { swap_id: *swap_id })?;

        let (current, required) = match swap.state {
            SwapState::WaitingConfirmations(c, r) => (c, r),
            _ => {
                return Err(Error::InvalidTransaction(format!(
                    "Swap {} is not in WaitingConfirmations (state: {:?}). Only confirmation count can be updated for waiting swaps.",
                    swap_id, swap.state
                )));
            }
        };

        if new_confirmations <= current {
            return Ok(());
        }

        swap.set_l1_txid_validation_block(block_hash, block_height);
        if new_confirmations >= required {
            swap.state = SwapState::ReadyToClaim;
        } else {
            swap.state =
                SwapState::WaitingConfirmations(new_confirmations, required);
        }

        self.save_swap(rwtxn, &swap)?;
        Ok(())
    }

    /// Reconstruct all swaps from the blockchain by scanning all blocks
    /// This is useful for:
    /// - Recovering from database corruption
    /// - Verifying swap database integrity
    /// - Syncing swap history for new nodes
    ///
    /// This function scans all blocks from genesis to tip and reconstructs
    /// all swaps from SwapCreate and SwapClaim transactions.
    pub fn reconstruct_swaps_from_blockchain(
        &self,
        rwtxn: &mut RwTxn,
        archive: &crate::archive::Archive,
        tip_hash: Option<BlockHash>,
    ) -> Result<u32, Error> {
        tracing::info!("Starting swap reconstruction from blockchain");

        // Get the tip hash
        let tip = tip_hash.or_else(|| self.try_get_tip(rwtxn).ok()?);
        let Some(tip) = tip else {
            tracing::warn!("No tip found, nothing to reconstruct");
            return Ok(0);
        };

        // Get tip height
        let tip_height = archive.get_height(rwtxn, tip).map_err(|e| {
            Error::InvalidTransaction(format!(
                "Failed to get tip height: {}",
                e
            ))
        })?;
        tracing::info!(
            tip_hash = %tip,
            tip_height = tip_height,
            "Reconstructing swaps from genesis to tip"
        );

        // Clear existing swaps database (we'll rebuild from blockchain)
        // But keep indexes - we'll rebuild them too
        tracing::info!("Collecting all block hashes from genesis to tip");

        // First, collect all block hashes from genesis to tip
        let mut block_hashes = Vec::new();
        let mut current_hash = Some(tip);
        while let Some(block_hash) = current_hash {
            block_hashes.push(block_hash);
            let header =
                archive.get_header(rwtxn, block_hash).map_err(|e| {
                    Error::InvalidTransaction(format!(
                        "Failed to get header: {}",
                        e
                    ))
                })?;
            current_hash = header.prev_side_hash;
        }

        // Reverse to process from genesis to tip
        block_hashes.reverse();

        tracing::info!(
            total_blocks = block_hashes.len(),
            "Processing {} blocks to reconstruct swaps",
            block_hashes.len()
        );

        let mut swap_count = 0;

        // Iterate forwards from genesis to tip
        for (height, block_hash) in block_hashes.iter().enumerate() {
            let height = height as u32;

            // Get block header and body
            let _header =
                archive.get_header(rwtxn, *block_hash).map_err(|e| {
                    Error::InvalidTransaction(format!(
                        "Failed to get header: {}",
                        e
                    ))
                })?;
            let body = archive.get_body(rwtxn, *block_hash).map_err(|e| {
                Error::InvalidTransaction(format!("Failed to get body: {}", e))
            })?;

            // Process transactions in reverse order (to handle claims before creates)
            // Actually, we should process in forward order to match how blocks were connected
            for transaction in &body.transactions {
                let txid = transaction.txid();

                // Fill transaction to get spent UTXOs (needed for swap reconstruction)
                let filled =
                    self.fill_transaction(rwtxn, &HashMap::new(), transaction)?;

                match &transaction.data {
                    TxData::SwapCreate {
                        swap_id,
                        parent_chain,
                        l1_txid_bytes,
                        required_confirmations,
                        l2_recipient,
                        l2_amount,
                        l1_recipient_address,
                        l1_amount,
                    } => {
                        let swap_id = SwapId(*swap_id);

                        // Reconstruct L1 txid
                        let l1_txid = SwapTxId::from_bytes(l1_txid_bytes);

                        // L2 creator = first input's address (only they may cancel/delete)
                        let l2_creator_address =
                            filled.spent_utxos.first().map(|o| o.address);

                        // Reconstruct swap object
                        let swap = Swap::new(
                            swap_id,
                            crate::types::SwapDirection::L2ToL1,
                            *parent_chain,
                            l1_txid,
                            Some(*required_confirmations),
                            *l2_recipient,
                            bitcoin::Amount::from_sat(*l2_amount),
                            l1_recipient_address.clone(),
                            bitcoin::Amount::from_sat(*l1_amount),
                            height,
                            None, // TODO: Add expiration support
                            l2_creator_address,
                        );

                        // Lock outputs for L2 → L1 swaps
                        // Only lock SwapPending outputs escrowed for this swap
                        // (never change outputs, never another swap's escrow),
                        // so a rescan reproduces exactly the set that block
                        // connection locked.
                        {
                            for (vout, output) in
                                filled.transaction.outputs.iter().enumerate()
                            {
                                if matches!(
                                    output.content,
                                    crate::types::OutputContent::SwapPending {
                                        swap_id: output_swap_id,
                                        ..
                                    } if output_swap_id == swap_id.0
                                ) {
                                    let outpoint = OutPoint::Regular {
                                        txid,
                                        vout: vout as u32,
                                    };
                                    // Only lock if not already locked (to handle reorgs)
                                    if self
                                        .is_output_locked_to_swap(
                                            rwtxn, &outpoint,
                                        )?
                                        .is_none()
                                    {
                                        self.lock_output_to_swap(
                                            rwtxn, &outpoint, &swap_id,
                                        )?;
                                    }
                                }
                            }
                        }

                        // Save swap (will overwrite if exists)
                        self.save_swap(rwtxn, &swap)?;
                        swap_count += 1;

                        if swap_count % 100 == 0 {
                            tracing::debug!(
                                reconstructed_swaps = swap_count,
                                current_height = height,
                                "Reconstructing swaps..."
                            );
                        }
                    }
                    TxData::SwapClaim {
                        swap_id,
                        l2_claimer_address: _,
                        proof_data,
                    } => {
                        let swap_id = SwapId(*swap_id);
                        let proof = proof_data
                            .as_deref()
                            .ok_or(Error::MissingL1Proof)?;
                        let (l1_txid, claimer) =
                            l1_proof::payment_summary(proof)?;

                        // Get swap and update its state
                        if let Some(mut swap) =
                            self.get_swap(rwtxn, &swap_id)?
                        {
                            // Unlock outputs
                            for (outpoint, _) in &filled.transaction.inputs {
                                if self
                                    .is_output_locked_to_swap(rwtxn, outpoint)?
                                    == Some(swap_id)
                                {
                                    self.unlock_output_from_swap(
                                        rwtxn, outpoint,
                                    )?;
                                }
                            }

                            // Mark swap as completed
                            swap.update_l1_txid(SwapTxId::from_bitcoin_txid(
                                &l1_txid,
                            ));
                            swap.set_l2_claimer_address(claimer);
                            swap.mark_completed();
                            self.save_swap(rwtxn, &swap)?;
                        } else {
                            tracing::warn!(
                                swap_id = %swap_id,
                                block_height = height,
                                "SwapClaim found but swap not found in database (may have been created in a later block)"
                            );
                        }
                    }
                    TxData::SwapAccept {
                        swap_id,
                        l2_claimer_address,
                    } => {
                        let swap_id = SwapId(*swap_id);
                        if self.get_swap(rwtxn, &swap_id)?.is_some() {
                            self.reserve_swap(
                                rwtxn,
                                &swap_id,
                                *l2_claimer_address,
                                height,
                            )?;
                        } else {
                            tracing::warn!(
                                swap_id = %swap_id,
                                block_height = height,
                                "SwapAccept found but swap not found in database"
                            );
                        }
                    }
                    TxData::SwapCancel { swap_id } => {
                        let swap_id = SwapId(*swap_id);
                        if let Some(mut swap) =
                            self.get_swap(rwtxn, &swap_id)?
                        {
                            for (outpoint, _) in &filled.transaction.inputs {
                                if self
                                    .is_output_locked_to_swap(rwtxn, outpoint)?
                                    == Some(swap_id)
                                {
                                    self.unlock_output_from_swap(
                                        rwtxn, outpoint,
                                    )?;
                                }
                            }
                            swap.state = SwapState::Cancelled;
                            self.save_swap(rwtxn, &swap)?;
                        } else {
                            tracing::warn!(
                                swap_id = %swap_id,
                                block_height = height,
                                "SwapCancel found but swap not found in database"
                            );
                        }
                    }
                    TxData::Regular => {}
                }
            }

            if height.is_multiple_of(1000) && height > 0 {
                tracing::info!(
                    processed_blocks = height,
                    total_blocks = block_hashes.len(),
                    reconstructed_swaps = swap_count,
                    "Reconstruction progress"
                );
            }
        }

        tracing::info!(
            reconstructed_swaps = swap_count,
            "Completed swap reconstruction from blockchain"
        );

        Ok(swap_count)
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::hashes::Hash as _;
    use sneed::Env;

    use super::*;
    use crate::types::{
        Address, Header, MerkleRoot, Network, NonZeroBitcoinBlockHash,
        OutPoint, Output, OutputContent, ParentChainType, Swap, SwapDirection,
        SwapState, SwapTxId, Transaction, Txid,
    };

    fn sat(value: u64) -> bitcoin::Amount {
        bitcoin::Amount::from_sat(value)
    }

    /// Build a `State` backed by a fresh temporary LMDB environment.
    fn test_state() -> (temp_dir::TempDir, Env, State) {
        let dir = temp_dir::TempDir::new().unwrap();
        let mut opts = heed::EnvOpenOptions::new();
        opts.map_size(10 * 1024 * 1024).max_dbs(State::NUM_DBS);
        let env = unsafe { Env::open(&opts, dir.path()) }.unwrap();
        let state = State::new(&env, Network::Regtest).unwrap();
        (dir, env, state)
    }

    /// Anchor for tests that do not check an L1 payment proof
    fn no_anchor() -> bitcoin::BlockHash {
        bitcoin::BlockHash::all_zeros()
    }

    const L1_RECIPIENT: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";

    fn l1_recipient() -> bitcoin::Address {
        L1_RECIPIENT
            .parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
            .unwrap()
            .require_network(bitcoin::Network::Regtest)
            .unwrap()
    }

    /// A regular (non-claim) transaction that spends a swap-locked output must
    /// be rejected by block validation, just as it is in the mempool.
    #[test]
    fn block_validation_rejects_spending_locked_output() {
        let (_dir, env, state) = test_state();
        let swap_id = SwapId([7u8; 32]);
        let outpoint = OutPoint::Regular {
            txid: Txid([9u8; 32]),
            vout: 0,
        };
        let locked_output = Output {
            address: Address([1u8; 20]),
            content: OutputContent::SwapPending {
                value: sat(50_000),
                swap_id: swap_id.0,
            },
        };
        let mut rwtxn = env.write_txn().unwrap();
        state
            .lock_output_to_swap(&mut rwtxn, &outpoint, &swap_id)
            .unwrap();
        rwtxn.commit().unwrap();

        let tx = Transaction {
            inputs: vec![(outpoint, [0u8; 32])].into(),
            proof: Default::default(),
            outputs: vec![Output {
                address: Address([2u8; 20]),
                content: OutputContent::Value(sat(50_000)),
            }]
            .into(),
            data: TxData::Regular,
        };
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(
            &state,
            &rotxn,
            &tx,
            &filled,
            no_anchor(),
        );
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "spending a locked output in a regular tx should be rejected, got {result:?}"
        );
    }

    /// An escrow output that a block body or the mempool made is not locked
    /// yet, so the fill step must refuse a spend of it.
    #[test]
    fn fill_rejects_spending_unconfirmed_escrow() {
        let (_dir, env, state) = test_state();
        let outpoint = OutPoint::Regular {
            txid: Txid([9u8; 32]),
            vout: 0,
        };
        let escrow = Output {
            address: Address([1u8; 20]),
            content: OutputContent::SwapPending {
                value: sat(50_000),
                swap_id: [7u8; 32],
            },
        };
        let tx = Transaction {
            inputs: vec![(outpoint, [0u8; 32])].into(),
            proof: Default::default(),
            outputs: vec![Output {
                address: Address([2u8; 20]),
                content: OutputContent::Value(sat(50_000)),
            }]
            .into(),
            data: TxData::Regular,
        };
        let rotxn = env.read_txn().unwrap();
        let unconfirmed = HashMap::from([(outpoint, escrow)]);
        let result = state.fill_transaction(&rotxn, &unconfirmed, &tx);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "spending an unconfirmed escrow output should be rejected, got {result:?}"
        );
    }

    /// A swap with `l2_amount` 50_000 escrowed in one locked output, either
    /// open (`l2_recipient == None`) or fixed to `recipient`.
    struct SwapFixture {
        _dir: temp_dir::TempDir,
        env: Env,
        state: State,
        swap: Swap,
        outpoint: OutPoint,
        locked_output: Output,
    }

    fn swap_fixture(l2_recipient: Option<Address>) -> SwapFixture {
        let (dir, env, state) = test_state();
        let creator = Address([5u8; 20]);
        let swap_id = SwapId([8u8; 32]);
        let outpoint = OutPoint::Regular {
            txid: Txid([1u8; 32]),
            vout: 0,
        };
        let locked_output = Output {
            address: creator,
            content: OutputContent::SwapPending {
                value: sat(50_000),
                swap_id: swap_id.0,
            },
        };
        let swap = Swap::new(
            swap_id,
            SwapDirection::L2ToL1,
            ParentChainType::Regtest,
            SwapTxId::Hash32([0u8; 32]),
            Some(2), // required_confirmations
            l2_recipient,
            sat(50_000),
            L1_RECIPIENT.to_string(),
            sat(40_000),
            0,
            None,
            Some(creator),
        );

        let mut rwtxn = env.write_txn().unwrap();
        state.save_swap(&mut rwtxn, &swap).unwrap();
        state
            .lock_output_to_swap(&mut rwtxn, &outpoint, &swap_id)
            .unwrap();
        rwtxn.commit().unwrap();

        SwapFixture {
            _dir: dir,
            env,
            state,
            swap,
            outpoint,
            locked_output,
        }
    }

    fn pre_specified_swap_state() -> (
        temp_dir::TempDir,
        Env,
        State,
        SwapId,
        OutPoint,
        Output,
        Address,
    ) {
        let recipient = Address([3u8; 20]);
        let SwapFixture {
            _dir,
            env,
            state,
            swap,
            outpoint,
            locked_output,
        } = swap_fixture(Some(recipient));
        (
            _dir,
            env,
            state,
            swap.id,
            outpoint,
            locked_output,
            recipient,
        )
    }

    /// A synthetic mainchain in `state.main_header_infos`: base block at
    /// height 100, the payment block at 101, then two more. Returns the proof
    /// for `payment` and the block hashes from the payment block up to the
    /// tip, so a test can pick its anchor (and thus the confirmation count).
    fn install_payment(
        state: &State,
        env: &Env,
        payment: &bitcoin::Transaction,
    ) -> (Vec<u8>, Vec<bitcoin::BlockHash>) {
        use crate::{
            state::l1_proof::test_support::{
                block_with, chain, header_info, proof_for,
            },
            types::proto::mainchain::BlockHeaderInfo,
        };
        let base = bitcoin::BlockHash::from_byte_array([1u8; 32]);
        let mut rwtxn = env.write_txn().unwrap();
        state
            .main_header_infos
            .put(
                &mut rwtxn,
                &base,
                &BlockHeaderInfo {
                    block_hash: NonZeroBitcoinBlockHash::new(base).unwrap(),
                    prev_block_hash: bitcoin::BlockHash::from_byte_array(
                        [0u8; 32],
                    ),
                    height: 100,
                    work: bitcoin::Work::from_be_bytes([0u8; 32]),
                },
            )
            .unwrap();
        let payment_block = block_with(base, payment.clone());
        state
            .main_header_infos
            .put(
                &mut rwtxn,
                &payment_block.block_hash(),
                &header_info(&payment_block, 101),
            )
            .unwrap();
        let mut hashes = vec![payment_block.block_hash()];
        for (block, info) in chain(payment_block.block_hash(), 101, 2) {
            state
                .main_header_infos
                .put(&mut rwtxn, &block.block_hash(), &info)
                .unwrap();
            hashes.push(block.block_hash());
        }
        rwtxn.commit().unwrap();
        (proof_for(&payment_block, payment), hashes)
    }

    /// An L1 payment of the swap's `l1_amount` to its recipient, committing
    /// to the swap and `claimer`.
    fn l1_payment(swap: &Swap, claimer: &Address) -> bitcoin::Transaction {
        crate::state::l1_proof::test_support::payment(
            &l1_recipient(),
            swap.l1_amount,
            Some(l1_proof::payment_commitment_script(&swap.id, claimer)),
        )
    }

    fn claim_tx(
        swap_id: SwapId,
        outpoint: OutPoint,
        declared_claimer: Option<Address>,
        outputs: Vec<(Address, u64)>,
        proof_data: Option<Vec<u8>>,
    ) -> Transaction {
        Transaction {
            inputs: vec![(outpoint, [0u8; 32])].into(),
            proof: Default::default(),
            outputs: outputs
                .into_iter()
                .map(|(address, value)| Output {
                    address,
                    content: OutputContent::Value(sat(value)),
                })
                .collect::<Vec<_>>()
                .into(),
            data: TxData::SwapClaim {
                swap_id: swap_id.0,
                l2_claimer_address: declared_claimer,
                proof_data,
            },
        }
    }

    fn validate_claim(
        fx: &SwapFixture,
        tx: &Transaction,
        anchor: bitcoin::BlockHash,
    ) -> Result<(), Error> {
        let filled = FilledTransaction {
            spent_utxos: vec![fx.locked_output.clone()],
            transaction: tx.clone(),
        };
        let rotxn = fx.env.read_txn().unwrap();
        validate_block_transaction(&fx.state, &rotxn, tx, &filled, anchor)
    }

    #[test]
    fn block_validation_rejects_claim_without_proof() {
        let fx = swap_fixture(None);
        let other = Address([4u8; 20]);
        let tx = claim_tx(
            fx.swap.id,
            fx.outpoint,
            Some(other),
            vec![(other, 50_000)],
            None,
        );
        let result = validate_claim(&fx, &tx, no_anchor());
        assert!(
            matches!(result, Err(Error::MissingL1Proof)),
            "claim without proof must be rejected, got {result:?}"
        );
    }

    #[test]
    fn block_validation_accepts_claim_with_proof_paying_committed_claimer() {
        let fx = swap_fixture(None);
        let claimer = Address([7u8; 20]);
        let (proof, hashes) = install_payment(
            &fx.state,
            &fx.env,
            &l1_payment(&fx.swap, &claimer),
        );
        let tx = claim_tx(
            fx.swap.id,
            fx.outpoint,
            None,
            vec![(claimer, 50_000)],
            Some(proof),
        );
        let result = validate_claim(&fx, &tx, hashes[1]);
        assert!(result.is_ok(), "honest claim must pass, got {result:?}");
    }

    #[test]
    fn block_validation_rejects_claim_paying_other_than_committed_claimer() {
        let fx = swap_fixture(None);
        let filler = Address([7u8; 20]);
        let other = Address([4u8; 20]);
        let (proof, hashes) =
            install_payment(&fx.state, &fx.env, &l1_payment(&fx.swap, &filler));
        for (declared, outputs, what) in [
            (Some(other), vec![(other, 50_000)], "declared and paid"),
            (None, vec![(other, 50_000)], "paid"),
            (None, vec![(filler, 1), (other, 49_999)], "underpaid"),
        ] {
            let tx = claim_tx(
                fx.swap.id,
                fx.outpoint,
                declared,
                outputs,
                Some(proof.clone()),
            );
            let result = validate_claim(&fx, &tx, hashes[2]);
            assert!(
                matches!(result, Err(Error::InvalidTransaction(_))),
                "{what} other must be rejected, got {result:?}"
            );
        }
    }

    #[test]
    fn block_validation_counts_confirmations_from_anchor() {
        let fx = swap_fixture(None);
        let claimer = Address([7u8; 20]);
        let (proof, hashes) = install_payment(
            &fx.state,
            &fx.env,
            &l1_payment(&fx.swap, &claimer),
        );
        let tx = claim_tx(
            fx.swap.id,
            fx.outpoint,
            None,
            vec![(claimer, 50_000)],
            Some(proof),
        );
        let early = validate_claim(&fx, &tx, hashes[0]);
        assert!(
            matches!(
                early,
                Err(Error::L1Proof(l1_proof::Error::NotEnoughConfirmations {
                    confirmations: 1,
                    required: 2
                }))
            ),
            "one confirmation must not satisfy two, got {early:?}"
        );
        assert!(validate_claim(&fx, &tx, hashes[2]).is_ok());
        let unknown = validate_claim(
            &fx,
            &tx,
            bitcoin::BlockHash::from_byte_array([9u8; 32]),
        );
        assert!(matches!(
            unknown,
            Err(Error::L1Proof(l1_proof::Error::UnknownAnchor(_)))
        ));
    }

    #[test]
    fn block_validation_rejects_proof_for_another_swap() {
        let fx = swap_fixture(None);
        let claimer = Address([7u8; 20]);
        let mut other = fx.swap.clone();
        other.id = SwapId([99u8; 32]);
        let (proof, hashes) =
            install_payment(&fx.state, &fx.env, &l1_payment(&other, &claimer));
        let tx = claim_tx(
            fx.swap.id,
            fx.outpoint,
            None,
            vec![(claimer, 50_000)],
            Some(proof),
        );
        let result = validate_claim(&fx, &tx, hashes[2]);
        assert!(
            matches!(
                result,
                Err(Error::L1Proof(l1_proof::Error::WrongSwap(_)))
            ),
            "proof for another swap must be rejected, got {result:?}"
        );
    }

    #[test]
    fn block_validation_pre_specified_swap_requires_payment_to_recipient() {
        let recipient = Address([3u8; 20]);
        let fx = swap_fixture(Some(recipient));
        let other = Address([4u8; 20]);

        let no_proof = claim_tx(
            fx.swap.id,
            fx.outpoint,
            None,
            vec![(recipient, 50_000)],
            None,
        );
        assert!(matches!(
            validate_claim(&fx, &no_proof, no_anchor()),
            Err(Error::MissingL1Proof)
        ));

        let (wrong_proof, hashes) =
            install_payment(&fx.state, &fx.env, &l1_payment(&fx.swap, &other));
        let tx = claim_tx(
            fx.swap.id,
            fx.outpoint,
            None,
            vec![(recipient, 50_000)],
            Some(wrong_proof),
        );
        assert!(matches!(
            validate_claim(&fx, &tx, hashes[2]),
            Err(Error::L1Proof(l1_proof::Error::ClaimerMismatch { .. }))
        ));

        let fx = swap_fixture(Some(recipient));
        let (proof, hashes) = install_payment(
            &fx.state,
            &fx.env,
            &l1_payment(&fx.swap, &recipient),
        );
        let honest = claim_tx(
            fx.swap.id,
            fx.outpoint,
            None,
            vec![(recipient, 50_000)],
            Some(proof.clone()),
        );
        assert!(validate_claim(&fx, &honest, hashes[2]).is_ok());
        let diverted = claim_tx(
            fx.swap.id,
            fx.outpoint,
            None,
            vec![(other, 50_000)],
            Some(proof),
        );
        assert!(matches!(
            validate_claim(&fx, &diverted, hashes[2]),
            Err(Error::InvalidTransaction(_))
        ));
    }

    #[test]
    fn mempool_claim_validates_proof_against_tip_anchor() {
        let fx = swap_fixture(None);
        let claimer = Address([7u8; 20]);
        let (proof, hashes) = install_payment(
            &fx.state,
            &fx.env,
            &l1_payment(&fx.swap, &claimer),
        );
        {
            let header = Header {
                merkle_root: MerkleRoot::from([0; 32]),
                prev_side_hash: None,
                prev_main_hash: hashes[2],
                roots: Vec::new(),
            };
            let tip = header.hash();
            let mut rwtxn = fx.env.write_txn().unwrap();
            fx.state.headers.put(&mut rwtxn, &tip, &header).unwrap();
            fx.state.tip.put(&mut rwtxn, &(), &tip).unwrap();
            rwtxn.commit().unwrap();
        }
        assert_eq!(fx.swap.state, SwapState::Pending, "no local fill observed");
        let tx = claim_tx(
            fx.swap.id,
            fx.outpoint,
            None,
            vec![(claimer, 50_000)],
            Some(proof.clone()),
        );
        let rotxn = fx.env.read_txn().unwrap();
        let result = validate_swap_claim(&fx.state, &rotxn, &tx);
        assert!(
            result.is_ok(),
            "mempool must accept a proven claim, got {result:?}"
        );

        let diverted = claim_tx(
            fx.swap.id,
            fx.outpoint,
            None,
            vec![(Address([4u8; 20]), 50_000)],
            Some(proof),
        );
        assert!(validate_swap_claim(&fx.state, &rotxn, &diverted).is_err());
    }

    /// A pre-specified swap already marked `ReadyToClaim` by local monitoring.
    fn ready_swap_state() -> (
        temp_dir::TempDir,
        Env,
        State,
        SwapId,
        OutPoint,
        Output,
        Address,
    ) {
        let recipient = Address([6u8; 20]);
        let SwapFixture {
            _dir,
            env,
            state,
            mut swap,
            outpoint,
            locked_output,
        } = swap_fixture(Some(recipient));
        swap.state = SwapState::ReadyToClaim;
        let mut rwtxn = env.write_txn().unwrap();
        state.save_swap(&mut rwtxn, &swap).unwrap();
        rwtxn.commit().unwrap();
        (
            _dir,
            env,
            state,
            swap.id,
            outpoint,
            locked_output,
            recipient,
        )
    }

    /// Set the tip height, so that `validating_height` reports `height`.
    fn set_height(env: &Env, state: &State, height: u32) {
        let mut rwtxn = env.write_txn().unwrap();
        // Validation looks at the *next* block, so store one below.
        state
            .height
            .put(&mut rwtxn, &(), &height.saturating_sub(1))
            .unwrap();
        rwtxn.commit().unwrap();
    }

    /// An open swap (`l2_recipient == None`). `reservation` is an on-chain
    /// `SwapAccept` — `(claimer, accepted_at_height)`.
    fn open_swap_state(
        reservation: Option<(Address, u32)>,
    ) -> (temp_dir::TempDir, Env, State, SwapId, OutPoint, Output) {
        let SwapFixture {
            _dir,
            env,
            state,
            swap,
            outpoint,
            locked_output,
        } = swap_fixture(None);
        if let Some((claimer, height)) = reservation {
            let mut rwtxn = env.write_txn().unwrap();
            state
                .reserve_swap(&mut rwtxn, &swap.id, claimer, height)
                .unwrap();
            rwtxn.commit().unwrap();
        }
        (_dir, env, state, swap.id, outpoint, locked_output)
    }

    fn accept_tx(
        swap_id: SwapId,
        claimer: Address,
        funding_owner: Address,
    ) -> (Transaction, FilledTransaction) {
        let outpoint = OutPoint::Regular {
            txid: Txid([42u8; 32]),
            vout: 0,
        };
        let tx = Transaction {
            inputs: vec![(outpoint, [0u8; 32])].into(),
            proof: Default::default(),
            outputs: vec![Output {
                address: funding_owner,
                content: OutputContent::Value(sat(900)),
            }]
            .into(),
            data: TxData::SwapAccept {
                swap_id: swap_id.0,
                l2_claimer_address: claimer,
            },
        };
        let filled = FilledTransaction {
            spent_utxos: vec![Output {
                address: funding_owner,
                content: OutputContent::Value(sat(1_000)),
            }],
            transaction: tx.clone(),
        };
        (tx, filled)
    }

    /// Validate a claim by `payer` at `height`, for a swap that `reserver`
    /// reserved at height 10
    fn validate_claim_of_reserved_swap(
        reserver: Address,
        payer: Address,
        height: u32,
    ) -> Result<(), Error> {
        let fx = swap_fixture(None);
        let mut rwtxn = fx.env.write_txn().unwrap();
        fx.state
            .reserve_swap(&mut rwtxn, &fx.swap.id, reserver, 10)
            .unwrap();
        rwtxn.commit().unwrap();
        set_height(&fx.env, &fx.state, height);
        let (proof, hashes) =
            install_payment(&fx.state, &fx.env, &l1_payment(&fx.swap, &payer));
        let tx = claim_tx(
            fx.swap.id,
            fx.outpoint,
            None,
            vec![(payer, 50_000)],
            Some(proof),
        );
        validate_claim(&fx, &tx, hashes[2])
    }

    #[test]
    fn live_reservation_decides_who_can_claim() {
        let reserver = Address([7u8; 20]);
        let other = Address([9u8; 20]);
        let lapses_at =
            10 + ParentChainType::Regtest.accept_expiration_blocks();
        for (payer, height, is_valid) in [
            (reserver, 12, true),
            (other, 12, false),
            (other, lapses_at - 1, false),
            (other, lapses_at, true),
            (reserver, lapses_at, true),
        ] {
            let result =
                validate_claim_of_reserved_swap(reserver, payer, height);
            match result {
                Ok(()) => assert!(is_valid, "{payer} at height {height}"),
                Err(Error::SwapClaimNotReserver {
                    claimer,
                    reserved_for,
                    ..
                }) => {
                    assert!(!is_valid, "{payer} at height {height}");
                    assert_eq!((claimer, reserved_for), (other, reserver));
                }
                Err(err) => panic!("{payer} at height {height}: {err:#}"),
            }
        }
    }

    /// Validate a `SwapAccept` at height 10 for a swap with these terms
    fn validate_accept_of_swap(
        expires_at_height: u32,
        required_confirmations: u32,
    ) -> Result<(), Error> {
        let mut fx = swap_fixture(None);
        fx.swap.expires_at_height = Some(expires_at_height);
        fx.swap.required_confirmations = required_confirmations;
        let mut rwtxn = fx.env.write_txn().unwrap();
        fx.state.save_swap(&mut rwtxn, &fx.swap).unwrap();
        rwtxn.commit().unwrap();
        set_height(&fx.env, &fx.state, 10);
        let claimer = Address([7u8; 20]);
        let (tx, filled) = accept_tx(fx.swap.id, claimer, claimer);
        let rotxn = fx.env.read_txn().unwrap();
        validate_block_transaction(&fx.state, &rotxn, &tx, &filled, no_anchor())
    }

    #[test]
    fn swap_accept_needs_time_for_a_full_reservation() {
        let lapses_at =
            10 + ParentChainType::Regtest.accept_expiration_blocks();
        assert!(validate_accept_of_swap(lapses_at, 1).is_ok());
        let result = validate_accept_of_swap(lapses_at - 1, 1);
        assert!(
            matches!(
                result,
                Err(Error::InvalidSwapAccept(
                    InvalidSwapAccept::ExpiresBeforeReservation { .. }
                ))
            ),
            "got {result:?}"
        );
    }

    #[test]
    fn swap_accept_needs_time_for_the_confirmations() {
        let max = ParentChainType::Regtest.accept_expiration_blocks() / 2;
        assert!(validate_accept_of_swap(1_000, max).is_ok());
        let result = validate_accept_of_swap(1_000, max + 1);
        assert!(
            matches!(
                result,
                Err(Error::InvalidSwapAccept(
                    InvalidSwapAccept::TooManyConfirmations { .. }
                ))
            ),
            "got {result:?}"
        );
    }

    #[test]
    fn swap_accept_reserves_open_swap() {
        let (_dir, env, state, swap_id, ..) = open_swap_state(None);
        set_height(&env, &state, 10);
        let claimer = Address([7u8; 20]);

        let (tx, filled) = accept_tx(swap_id, claimer, claimer);
        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(
            &state,
            &rotxn,
            &tx,
            &filled,
            no_anchor(),
        );
        assert!(result.is_ok(), "valid accept should pass, got {result:?}");
    }

    /// Proof of control: reserving for an address you do not own would let
    /// anyone park every open swap for free.
    #[test]
    fn swap_accept_rejects_claimer_without_matching_input() {
        let (_dir, env, state, swap_id, ..) = open_swap_state(None);
        set_height(&env, &state, 10);
        let claimer = Address([7u8; 20]);
        let someone_else = Address([9u8; 20]);

        let (tx, filled) = accept_tx(swap_id, claimer, someone_else);
        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(
            &state,
            &rotxn,
            &tx,
            &filled,
            no_anchor(),
        );
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "accept without an input from the claimer must be rejected, got {result:?}"
        );
    }

    /// First reservation wins while it is live.
    #[test]
    fn swap_accept_rejects_double_reservation() {
        let first = Address([7u8; 20]);
        let (_dir, env, state, swap_id, ..) =
            open_swap_state(Some((first, 10)));
        set_height(&env, &state, 12);
        let second = Address([9u8; 20]);

        let (tx, filled) = accept_tx(swap_id, second, second);
        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(
            &state,
            &rotxn,
            &tx,
            &filled,
            no_anchor(),
        );
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "second accept during a live reservation must be rejected, got {result:?}"
        );
    }

    /// ...but a lapsed reservation releases the swap, so a griefer can only
    /// stall the market for one window per fee paid.
    #[test]
    fn swap_accept_allowed_after_reservation_lapses() {
        let first = Address([7u8; 20]);
        let (_dir, env, state, swap_id, ..) =
            open_swap_state(Some((first, 10)));
        let window = ParentChainType::Regtest.accept_expiration_blocks();
        set_height(&env, &state, 10 + window);
        let second = Address([9u8; 20]);

        let (tx, filled) = accept_tx(swap_id, second, second);
        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(
            &state,
            &rotxn,
            &tx,
            &filled,
            no_anchor(),
        );
        assert!(
            result.is_ok(),
            "accept after the window should pass, got {result:?}"
        );
    }

    /// Pre-specified swaps already have a recipient; reserving one is
    /// meaningless and must not overwrite it.
    #[test]
    fn swap_accept_rejects_pre_specified_swap() {
        let (_dir, env, state, swap_id, ..) = pre_specified_swap_state();
        set_height(&env, &state, 10);
        let claimer = Address([7u8; 20]);

        let (tx, filled) = accept_tx(swap_id, claimer, claimer);
        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(
            &state,
            &rotxn,
            &tx,
            &filled,
            no_anchor(),
        );
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "accepting a pre-specified swap must be rejected, got {result:?}"
        );
    }

    fn cancel_tx(
        swap_id: SwapId,
        escrow: &[(OutPoint, Output)],
    ) -> (Transaction, FilledTransaction) {
        let tx = Transaction {
            inputs: escrow
                .iter()
                .map(|(outpoint, _)| (*outpoint, [0u8; 32]))
                .collect::<Vec<_>>()
                .into(),
            proof: Default::default(),
            outputs: vec![Output {
                address: Address([5u8; 20]),
                content: OutputContent::Value(sat(49_000)),
            }]
            .into(),
            data: TxData::SwapCancel { swap_id: swap_id.0 },
        };
        let filled = FilledTransaction {
            spent_utxos: escrow
                .iter()
                .map(|(_, output)| output.clone())
                .collect(),
            transaction: tx.clone(),
        };
        (tx, filled)
    }

    fn validate_cancel(
        env: &Env,
        state: &State,
        tx: &Transaction,
        filled: &FilledTransaction,
    ) -> Result<(), Error> {
        let rotxn = env.read_txn().unwrap();
        validate_block_transaction(state, &rotxn, tx, filled, no_anchor())
    }

    #[test]
    fn swap_cancel_frees_unreserved_open_swap() -> anyhow::Result<()> {
        let (_dir, env, state, swap_id, outpoint, locked_output) =
            open_swap_state(None);
        set_height(&env, &state, 10);
        let (tx, filled) = cancel_tx(swap_id, &[(outpoint, locked_output)]);
        validate_cancel(&env, &state, &tx, &filled)?;

        let mut rwtxn = env.write_txn()?;
        connect_block_transaction(&state, &mut rwtxn, &filled, tx.txid(), 10)?;
        anyhow::ensure!(
            state.is_output_locked_to_swap(&rwtxn, &outpoint)?.is_none()
        );
        let swap = state.get_swap(&rwtxn, &swap_id)?.unwrap();
        anyhow::ensure!(swap.state == SwapState::Cancelled);

        state.stxos.put(
            &mut rwtxn,
            &OutPointKey::from(&outpoint),
            &crate::types::SpentOutput {
                output: filled.spent_utxos[0].clone(),
                inpoint: crate::types::InPoint::Regular {
                    txid: tx.txid(),
                    vin: 0,
                },
            },
        )?;
        disconnect_block_transaction(&state, &mut rwtxn, &tx, tx.txid())?;
        anyhow::ensure!(
            state.is_output_locked_to_swap(&rwtxn, &outpoint)? == Some(swap_id)
        );
        let swap = state.get_swap(&rwtxn, &swap_id)?.unwrap();
        anyhow::ensure!(swap.state == SwapState::Pending);
        Ok(())
    }

    #[test]
    fn swap_cancel_rejects_live_reservation() {
        let (_dir, env, state, swap_id, outpoint, locked_output) =
            open_swap_state(Some((Address([7u8; 20]), 10)));
        set_height(&env, &state, 12);
        let (tx, filled) = cancel_tx(swap_id, &[(outpoint, locked_output)]);
        let result = validate_cancel(&env, &state, &tx, &filled);
        assert!(
            matches!(
                result,
                Err(Error::InvalidSwapCancel(
                    InvalidSwapCancel::Reserved { .. }
                ))
            ),
            "cancel of a reserved swap must be rejected, got {result:?}"
        );
    }

    #[test]
    fn swap_cancel_allowed_after_reservation_lapses() {
        let (_dir, env, state, swap_id, outpoint, locked_output) =
            open_swap_state(Some((Address([7u8; 20]), 10)));
        let window = ParentChainType::Regtest.accept_expiration_blocks();
        set_height(&env, &state, 10 + window);
        let (tx, filled) = cancel_tx(swap_id, &[(outpoint, locked_output)]);
        let result = validate_cancel(&env, &state, &tx, &filled);
        assert!(result.is_ok(), "got {result:?}");
    }

    #[test]
    fn swap_cancel_rejects_claimed_swap() {
        let SwapFixture {
            _dir,
            env,
            state,
            mut swap,
            outpoint,
            locked_output,
        } = swap_fixture(None);
        swap.mark_completed();
        let mut rwtxn = env.write_txn().unwrap();
        state.save_swap(&mut rwtxn, &swap).unwrap();
        rwtxn.commit().unwrap();
        set_height(&env, &state, 10);
        let (tx, filled) = cancel_tx(swap.id, &[(outpoint, locked_output)]);
        let result = validate_cancel(&env, &state, &tx, &filled);
        assert!(
            matches!(
                result,
                Err(Error::InvalidSwapCancel(
                    InvalidSwapCancel::Claimed { .. }
                ))
            ),
            "cancel of a claimed swap must be rejected, got {result:?}"
        );
    }

    /// The fixed recipient may have paid on L1 already, with no reservation
    #[test]
    fn swap_cancel_rejects_pre_specified_swap() {
        let (_dir, env, state, swap_id, outpoint, locked_output, _) =
            pre_specified_swap_state();
        set_height(&env, &state, 10);
        let (tx, filled) = cancel_tx(swap_id, &[(outpoint, locked_output)]);
        let result = validate_cancel(&env, &state, &tx, &filled);
        assert!(
            matches!(
                result,
                Err(Error::InvalidSwapCancel(
                    InvalidSwapCancel::PreSpecified { .. }
                ))
            ),
            "cancel of a pre-specified swap must be rejected, got {result:?}"
        );
    }

    #[test]
    fn swap_cancel_rejects_escrow_left_locked() {
        let (_dir, env, state, swap_id, outpoint, locked_output) =
            open_swap_state(None);
        let second_outpoint = OutPoint::Regular {
            txid: Txid([2u8; 32]),
            vout: 0,
        };
        let mut rwtxn = env.write_txn().unwrap();
        state
            .lock_output_to_swap(&mut rwtxn, &second_outpoint, &swap_id)
            .unwrap();
        rwtxn.commit().unwrap();
        set_height(&env, &state, 10);
        let (tx, filled) = cancel_tx(swap_id, &[(outpoint, locked_output)]);
        let result = validate_cancel(&env, &state, &tx, &filled);
        assert!(
            matches!(
                result,
                Err(Error::InvalidSwapCancel(
                    InvalidSwapCancel::EscrowNotSpent { .. }
                ))
            ),
            "cancel that leaves escrow locked must be rejected, got {result:?}"
        );
    }

    #[test]
    fn swap_cancel_rejects_escrow_of_another_owner() {
        let (_dir, env, state, swap_id, outpoint, mut locked_output) =
            open_swap_state(None);
        locked_output.address = Address([9u8; 20]);
        set_height(&env, &state, 10);
        let (tx, filled) = cancel_tx(swap_id, &[(outpoint, locked_output)]);
        let result = validate_cancel(&env, &state, &tx, &filled);
        assert!(
            matches!(
                result,
                Err(Error::InvalidSwapCancel(
                    InvalidSwapCancel::EscrowNotToCreator { .. }
                ))
            ),
            "cancel of escrow that does not pay the creator must be rejected, got {result:?}"
        );
    }

    /// Build a `SwapCreate` declaring `l2_amount`, escrowing `escrowed` in a
    /// `SwapPending` output and keeping `change` as a regular output, funded by
    /// a single input worth `l2_amount` plus a fee.
    fn swap_create_tx(
        l2_amount: u64,
        escrowed: u64,
        change: u64,
    ) -> (Transaction, FilledTransaction) {
        let sender = Address([12u8; 20]);
        let recipient = Address([13u8; 20]);
        let l1_recipient_address = L1_RECIPIENT.to_string();
        let l1_amount = sat(40_000);
        let swap_id = SwapId::from_l2_to_l1(
            &l1_recipient_address,
            l1_amount,
            &sender,
            Some(&recipient),
        );
        let funding = Output {
            address: sender,
            content: OutputContent::Value(sat(l2_amount + 1_000)),
        };
        let tx = Transaction {
            inputs: vec![(
                OutPoint::Regular {
                    txid: Txid([3u8; 32]),
                    vout: 0,
                },
                [0u8; 32],
            )]
            .into(),
            proof: Default::default(),
            outputs: vec![
                Output {
                    address: recipient,
                    content: OutputContent::SwapPending {
                        value: sat(escrowed),
                        swap_id: swap_id.0,
                    },
                },
                Output {
                    address: sender,
                    content: OutputContent::Value(sat(change)),
                },
            ]
            .into(),
            data: TxData::SwapCreate {
                swap_id: swap_id.0,
                parent_chain: ParentChainType::Regtest,
                l1_txid_bytes: vec![0u8; 32],
                required_confirmations: 1,
                l2_recipient: Some(recipient),
                l2_amount,
                l1_recipient_address,
                l1_amount: l1_amount.to_sat(),
            },
        };
        let filled = FilledTransaction {
            spent_utxos: vec![funding],
            transaction: tx.clone(),
        };
        (tx, filled)
    }

    #[test]
    fn swap_create_rejects_other_chain_and_bad_recipient() {
        let (_dir, env, state) = test_state();
        let rotxn = env.read_txn().unwrap();

        let (mut tx, _) = swap_create_tx(10_000, 10_000, 500);
        let TxData::SwapCreate { parent_chain, .. } = &mut tx.data else {
            unreachable!()
        };
        *parent_chain = ParentChainType::Signet;
        let filled = FilledTransaction {
            spent_utxos: vec![Output {
                address: Address([12u8; 20]),
                content: OutputContent::Value(sat(11_000)),
            }],
            transaction: tx.clone(),
        };
        let result = validate_swap_create(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(ref msg)) if msg.contains("must target")),
            "a swap to another chain must be rejected, got {result:?}"
        );

        let (mut tx, _) = swap_create_tx(10_000, 10_000, 500);
        let TxData::SwapCreate {
            l1_recipient_address,
            swap_id,
            ..
        } = &mut tx.data
        else {
            unreachable!()
        };
        *l1_recipient_address = "not-an-address".to_string();
        *swap_id = SwapId::from_l2_to_l1(
            "not-an-address",
            sat(40_000),
            &Address([12u8; 20]),
            Some(&Address([13u8; 20])),
        )
        .0;
        let filled = FilledTransaction {
            spent_utxos: vec![Output {
                address: Address([12u8; 20]),
                content: OutputContent::Value(sat(11_000)),
            }],
            transaction: tx.clone(),
        };
        let result = validate_swap_create(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(ref msg)) if msg.contains("not a valid")),
            "bad recipient must be rejected, got {result:?}"
        );
    }

    /// A `SwapCreate` that declares an `l2_amount` larger than the value it
    /// actually escrows in `SwapPending` outputs must be rejected. Only those
    /// outputs are locked, so the remainder is change the creator keeps while
    /// the claim is still obliged to pay the recipient the declared amount.
    #[test]
    fn swap_create_rejects_under_escrowed_amount() {
        let (_dir, env, state) = test_state();
        let (tx, filled) = swap_create_tx(10_000, 1_000, 9_000);

        let rotxn = env.read_txn().unwrap();
        let result = validate_swap_create(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "under-escrowed SwapCreate should be rejected, got {result:?}"
        );
    }

    /// The wallet-shaped `SwapCreate` — the full `l2_amount` in a single
    /// `SwapPending` output plus a change output — must still be accepted.
    #[test]
    fn swap_create_accepts_fully_escrowed_amount() {
        let (_dir, env, state) = test_state();
        let (tx, filled) = swap_create_tx(10_000, 10_000, 500);

        let rotxn = env.read_txn().unwrap();
        let result = validate_swap_create(&state, &rotxn, &tx, &filled);
        assert!(
            result.is_ok(),
            "fully escrowed SwapCreate should be accepted, got {result:?}"
        );
    }

    /// `SwapPending` outputs carrying a different swap's id do not count
    /// towards the escrow, since block connection does not lock them for this
    /// swap.
    #[test]
    fn swap_create_rejects_escrow_tagged_with_other_swap() {
        let (_dir, env, state) = test_state();
        let (mut tx, filled) = swap_create_tx(10_000, 10_000, 500);
        tx.outputs.0[0].content = OutputContent::SwapPending {
            value: sat(10_000),
            swap_id: [42u8; 32],
        };
        let filled = FilledTransaction {
            spent_utxos: filled.spent_utxos,
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_swap_create(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "escrow tagged with another swap should not count, got {result:?}"
        );
    }

    /// Reversing the block that created a swap must always succeed, even when
    /// local L1 monitoring has already advanced the swap past `Pending` (e.g. to
    /// `ReadyToClaim`). `disconnect_tip` deletes the swap via
    /// `delete_swap_unchecked`, so that helper must never refuse based on state;
    /// otherwise a sidechain reorg that removes the creating block aborts and the
    /// node is wedged on the losing branch.
    #[test]
    fn delete_swap_unchecked_deletes_ready_to_claim_swap() {
        let (_dir, env, state, swap_id, ..) = ready_swap_state();

        let mut rwtxn = env.write_txn().unwrap();
        let result = state.delete_swap_unchecked(&mut rwtxn, &swap_id);
        assert!(
            result.is_ok(),
            "rollback deletion of a ReadyToClaim swap must succeed, got {result:?}"
        );
        assert!(
            state.get_swap(&rwtxn, &swap_id).unwrap().is_none(),
            "swap should be gone after rollback deletion"
        );
    }

    #[test]
    fn expiry_does_not_depend_on_the_local_l1_progress() -> anyhow::Result<()> {
        for swap_state in [
            SwapState::Pending,
            SwapState::WaitingConfirmations(1, 2),
            SwapState::ReadyToClaim,
        ] {
            let mut fx = swap_fixture(None);
            fx.swap.state = swap_state.clone();
            fx.swap.expires_at_height = Some(50);
            let mut rwtxn = fx.env.write_txn()?;
            fx.state.save_swap(&mut rwtxn, &fx.swap)?;

            let () = expire_swaps(&fx.state, &mut rwtxn, 49)?;
            assert_eq!(
                fx.state.is_output_locked_to_swap(&rwtxn, &fx.outpoint)?,
                Some(fx.swap.id)
            );
            let () = expire_swaps(&fx.state, &mut rwtxn, 50)?;
            assert_eq!(
                fx.state.is_output_locked_to_swap(&rwtxn, &fx.outpoint)?,
                None
            );
            let () = disconnect_expired_swaps(&fx.state, &mut rwtxn, 50)?;
            assert_eq!(
                fx.state.is_output_locked_to_swap(&rwtxn, &fx.outpoint)?,
                Some(fx.swap.id)
            );
            assert_eq!(
                fx.state
                    .get_swap(&rwtxn, &fx.swap.id)?
                    .map(|swap| swap.state),
                Some(swap_state)
            );
        }
        Ok(())
    }

    #[test]
    fn connect_records_the_proven_payment() -> anyhow::Result<()> {
        let fx = swap_fixture(None);
        let claimer = Address([7; 20]);
        let payment = l1_payment(&fx.swap, &claimer);
        let (proof, _) = install_payment(&fx.state, &fx.env, &payment);
        let tx = claim_tx(
            fx.swap.id,
            fx.outpoint,
            None,
            vec![(claimer, 50_000)],
            Some(proof),
        );
        let txid = tx.txid();
        let filled = FilledTransaction {
            spent_utxos: vec![fx.locked_output.clone()],
            transaction: tx,
        };
        let mut rwtxn = fx.env.write_txn()?;
        let () =
            connect_block_transaction(&fx.state, &mut rwtxn, &filled, txid, 5)?;
        let swap = fx
            .state
            .get_swap(&rwtxn, &fx.swap.id)?
            .ok_or_else(|| anyhow::anyhow!("no swap"))?;
        assert_eq!(swap.state, SwapState::Completed);
        assert_eq!(swap.l1_txid.to_hex(), payment.compute_txid().to_string());
        assert_eq!(swap.l2_claimer_address, Some(claimer));
        Ok(())
    }
}
