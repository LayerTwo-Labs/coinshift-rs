//! Swap validation and processing

use std::collections::{HashMap, HashSet};

use fallible_iterator::FallibleIterator as _;
use sneed::{RoTxn, RwTxn, db::error::Error as DbError};

use crate::{
    parent_chain_rpc::{ParentChainRpcClient, RpcConfig},
    state::{Error, State, SwapDiagnostic},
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
        parent_chain: _,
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
/// Every rule here is decided from block data alone, which is the point — the
/// resulting `Swap::accepted_by` is identical on every node, so claim
/// validation can rely on it (see [`validate_swap_claim_consensus`]).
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

    // First reservation wins while it is live; a lapsed one releases the swap.
    if let Some(reservation) = state.get_swap_reservation(rotxn, &swap_id)?
        && reservation.is_live_at(swap.parent_chain, height)
    {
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

/// Validate a SwapClaim transaction in the mempool.
///
/// This is [`validate_swap_claim_consensus`] plus the node-local checks that
/// consensus deliberately omits: that this node has seen the swap reach
/// `ReadyToClaim`, and for open swaps that it has observed the L1 fill. Those
/// come from each node's own parent-chain monitoring, so they can legitimately
/// differ between nodes and must never gate block validation.
///
/// Everything that decides *who gets paid* now lives in the consensus half, so
/// the two paths cannot drift apart the way they had.
pub fn validate_swap_claim(
    state: &State,
    rotxn: &RoTxn,
    transaction: &Transaction,
    _filled_transaction: &FilledTransaction,
) -> Result<(), Error> {
    let TxData::SwapClaim { swap_id, .. } = &transaction.data else {
        return Err(Error::InvalidTransaction(
            "Expected SwapClaim transaction".to_string(),
        ));
    };

    let swap_id = SwapId(*swap_id);

    let swap = state
        .get_swap(rotxn, &swap_id)?
        .ok_or(Error::SwapNotFound { swap_id })?;

    if !matches!(swap.state, SwapState::ReadyToClaim) {
        return Err(Error::InvalidTransaction(format!(
            "Swap {} is not ready to claim (state: {:?})",
            swap_id, swap.state
        )));
    }

    // For open swaps, verify this node has seen the L1 side filled.
    if swap.l2_recipient.is_none() {
        let zero_hash32 = [0u8; 32];
        let has_l1_tx = !matches!(swap.l1_txid, SwapTxId::Hash32(h) if h == zero_hash32)
            && !matches!(swap.l1_txid, SwapTxId::Hash(ref v) if v.is_empty() || v.iter().all(|&b| b == 0));

        if !has_l1_tx {
            return Err(Error::InvalidTransaction(
                "Open swap cannot be claimed until L1 transaction is detected"
                    .to_string(),
            ));
        }
    }

    validate_swap_claim_consensus(state, rotxn, transaction)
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

/// Validate the deterministic swap rules for a `SwapClaim` during block
/// validation.
///
/// Unlike [`validate_swap_claim`], this does not inspect the swap's `state`
/// (`ReadyToClaim`) or whether an L1 transaction has been detected. Those are
/// derived from each node's own parent-chain monitoring (see
/// `two_way_peg_data::query_and_update_swap`) and are not part of consensus, so
/// `connect` trusts the block and advances the local state to match. Enforcing
/// them here would let a node that has not yet observed the L1 fill reject an
/// otherwise valid block.
///
/// What *is* enforced: the claim spends an output locked to its swap, spends
/// nothing locked to another swap, and pays the full `l2_amount` to the address
/// entitled to it — the recipient fixed at creation for a pre-specified swap,
/// or the holder of a live `SwapAccept` reservation for an open one. Both come
/// from block data, so every node reaches the same verdict.
pub fn validate_swap_claim_consensus(
    state: &State,
    rotxn: &RoTxn,
    transaction: &Transaction,
) -> Result<(), Error> {
    let TxData::SwapClaim {
        swap_id,
        l2_claimer_address,
        ..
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

    let height = validating_height(state, rotxn)?;

    // Fail closed if the swap record cannot be read. `State::get_swap` reports a
    // corrupted record as `Ok(None)`, and skipping the payout rule in that case
    // would let the escrow be spent to anywhere — on whichever nodes happened to
    // hit the bad record, which is also how nodes would come to disagree.
    let swap = state
        .get_swap(rotxn, &swap_id)?
        .ok_or(Error::SwapNotFound { swap_id })?;
    {
        // Who is entitled to the escrow, according to the chain alone.
        let Some(expected_recipient) =
            state.entitled_claimer_at(rotxn, &swap, height)?
        else {
            return Err(Error::InvalidTransaction(format!(
                "Open swap {} has no live reservation at height {}; it must be \
                 reserved by a SwapAccept before it can be claimed",
                swap_id, height
            )));
        };

        // The claim may still carry the legacy `l2_claimer_address` field. If
        // it does, it must agree with the reservation rather than override it.
        if let Some(declared) = l2_claimer_address
            && *declared != expected_recipient
        {
            return Err(Error::InvalidTransaction(format!(
                "SwapClaim declares claimer {} but swap {} is reserved for {}",
                declared, swap_id, expected_recipient
            )));
        }

        // Paying the recipient a token amount and keeping the rest is the same
        // theft with an extra output, so require the full amount.
        let amount_to_recipient =
            amount_paid_to(transaction, &expected_recipient)?;
        if amount_to_recipient < swap.l2_amount {
            return Err(Error::InvalidTransaction(format!(
                "SwapClaim must pay at least {} to {}, but pays {}",
                swap.l2_amount, expected_recipient, amount_to_recipient
            )));
        }
    }

    Ok(())
}

/// Validate swap consensus rules for a single transaction in a block.
///
/// Block validation must enforce the same swap rules as the mempool path in
/// [`State::validate_transaction`]; otherwise a miner could include a swap
/// transaction that no node would accept from the mempool, e.g. a regular
/// transaction spending a swap-locked output, or a claim that pays the attacker
/// instead of the swap recipient. `SwapClaim` uses the consensus subset that
/// ignores node-local L1 state; see [`validate_swap_claim_consensus`].
pub fn validate_block_transaction(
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
            validate_swap_claim_consensus(state, rotxn, transaction)
        }
        TxData::SwapAccept { .. } => {
            validate_swap_accept(state, rotxn, transaction, filled_transaction)
        }
        TxData::Regular => {
            validate_no_locked_outputs(state, rotxn, transaction)
        }
    }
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
            validate_swap_claim(state, rotxn, transaction, filled_transaction)
        }
        TxData::SwapAccept { .. } => {
            validate_swap_accept(state, rotxn, transaction, filled_transaction)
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
            l2_claimer_address,
            ..
        } => {
            let swap_id = SwapId(*swap_id);
            let mut swap = state
                .get_swap(rwtxn, &swap_id)?
                .ok_or(Error::SwapNotFound { swap_id })?;
            // If this node has not yet observed the L1 fill (swap state set
            // by local, non-deterministic L1 monitoring), trust the block and
            // advance the swap to ReadyToClaim.
            if !matches!(swap.state, SwapState::ReadyToClaim) {
                tracing::warn!(
                    %swap_id,
                    state = ?swap.state,
                    "SwapClaim in block but local swap not ReadyToClaim; \
                     advancing state to match block"
                );
                swap.state = SwapState::ReadyToClaim;
                state.save_swap(rwtxn, &swap)?;
            }
            if swap.l2_recipient.is_none() && l2_claimer_address.is_none() {
                return Err(Error::InvalidTransaction(
                    "Open swap claim requires l2_claimer_address".to_string(),
                ));
            }
            for (outpoint, _) in &filled.transaction.inputs {
                if state.is_output_locked_to_swap(rwtxn, outpoint)?
                    == Some(swap_id)
                {
                    state.unlock_output_from_swap(rwtxn, outpoint)?;
                }
            }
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
        TxData::Regular => {}
    }
    Ok(())
}

/// Process coinshift transactions - update swap states based on L1 transactions
/// This should be called when connecting 2WPD to check for L1 transactions
/// that match pending swaps.
///
/// IMPORTANT: This queries the SWAP TARGET CHAIN (e.g., Signet), NOT the sidechain's
/// mainchain (e.g., Regtest). The swap target chain is specified in swap.parent_chain.
///
/// Flow:
/// 1. Get all pending swaps
/// 2. For each swap, query swap.parent_chain (e.g., Signet) for transactions
/// 3. Match transactions by: l1_recipient_address and l1_amount
/// 4. Update swap state based on found transactions and confirmations
///
/// **BMM / header chain / merkle proof:** None of these are used for swap L1
/// verification in this repo. L1 presence and confirmations are taken from the
/// configured parent chain RPC only (no BMM reports, no per–parent-chain header
/// chain for swaps, no merkle proof of L1 tx in block).
///
/// Query L1 blockchain for matching transactions and update swap.
///
/// `block_hash` and `block_height` are the sidechain block where this
/// validation occurs.
///
/// Enforces L1 transaction uniqueness: the same (parent_chain, l1_txid) must
/// not be associated with more than one swap. Uses `get_swap_by_l1_txid` before
/// accepting a new L1 tx.
#[allow(clippy::too_many_arguments)]
fn query_and_update_swap(
    state: &State,
    rwtxn: &mut RwTxn,
    rpc_config: &RpcConfig,
    swap: &mut Swap,
    block_hash: BlockHash,
    block_height: u32,
) -> Result<bool, Error> {
    let client = ParentChainRpcClient::new(rpc_config.clone());
    let amount_sats = swap.l1_amount.to_sat();

    // Find transactions matching address and amount
    let matches = client.find_transactions_by_address_and_amount(
        &swap.l1_recipient_address,
        amount_sats,
    )?;

    if matches.is_empty() {
        return Ok(false);
    }

    // Only accept transactions that are confirmed and included in a block,
    // and not older than the chain's max L1 tx age
    let max_age = swap.parent_chain.max_l1_tx_age_blocks();
    let matches: Vec<_> = matches
        .into_iter()
        .filter(|(_, tx_info)| {
            if tx_info.confirmations == 0 || tx_info.blockheight.is_none() {
                return false;
            }
            if tx_info.confirmations > max_age {
                tracing::info!(
                    swap_id = %swap.id,
                    l1_txid = %tx_info.txid,
                    confirmations = %tx_info.confirmations,
                    max_age = %max_age,
                    "Rejecting L1 tx: too old (confirmations exceed max_l1_tx_age_blocks)"
                );
                return false;
            }
            true
        })
        .collect();
    if matches.is_empty() {
        tracing::debug!(
            swap_id = %swap.id,
            "No confirmed or block-included L1 match; rejecting unconfirmed, mempool-only, or too-old tx"
        );
        return Ok(false);
    }

    // Use the first valid match (most recent transaction)
    // In a production system, you might want to handle multiple matches differently
    let (sender_address, tx_info) = &matches[0];

    // Convert txid string from parent chain RPC (RPC byte order) to SwapTxId (canonical storage)
    let l1_txid = SwapTxId::from_hex_rpc(&tx_info.txid)
        .map_err(|_| crate::parent_chain_rpc::Error::InvalidResponse)?;

    // Check if this is an update or new detection
    let zero_hash32 = [0u8; 32];
    let is_new = matches!(swap.l1_txid, SwapTxId::Hash32(h) if h == zero_hash32)
        || matches!(swap.l1_txid, SwapTxId::Hash(ref v) if v.is_empty() || v.iter().all(|&b| b == 0));

    if is_new {
        // L1 transaction uniqueness: do not accept an L1 tx already used by another swap
        if let Some(existing) =
            state.get_swap_by_l1_txid(rwtxn, &swap.parent_chain, &l1_txid)?
            && existing.id != swap.id
        {
            tracing::info!(
                swap_id = %swap.id,
                existing_swap_id = %existing.id,
                l1_txid = %tx_info.txid,
                "Rejecting L1 tx already associated with another swap"
            );
            return Ok(false);
        }

        // New L1 transaction detected
        tracing::info!(
            swap_id = %swap.id,
            l1_txid = %tx_info.txid,
            confirmations = %tx_info.confirmations,
            sender = %sender_address,
            is_open_swap = %swap.l2_recipient.is_none(),
            "Detected new L1 transaction for swap"
        );

        // Update swap with L1 transaction
        // For open swaps, we don't store the sender address here - the claimer will provide
        // their L2 address when claiming, and we'll verify they sent the L1 transaction
        swap.update_l1_txid(l1_txid);

        // Save the sidechain block reference where this validation occurred
        swap.set_l1_txid_validation_block(block_hash, block_height);

        // Update state based on confirmations
        if tx_info.confirmations >= swap.required_confirmations {
            swap.state = SwapState::ReadyToClaim;
        } else {
            swap.state = SwapState::WaitingConfirmations(
                tx_info.confirmations,
                swap.required_confirmations,
            );
        }

        Ok(true)
    } else {
        // Update confirmations for existing transaction
        let current_confirmations = match swap.state {
            SwapState::WaitingConfirmations(current, _) => current,
            _ => 0,
        };

        if tx_info.confirmations > current_confirmations {
            tracing::debug!(
                swap_id = %swap.id,
                old_confirmations = %current_confirmations,
                new_confirmations = %tx_info.confirmations,
                "Updating swap confirmations"
            );

            if tx_info.confirmations >= swap.required_confirmations {
                swap.state = SwapState::ReadyToClaim;
            } else {
                swap.state = SwapState::WaitingConfirmations(
                    tx_info.confirmations,
                    swap.required_confirmations,
                );
            }

            Ok(true)
        } else {
            Ok(false)
        }
    }
}

fn process_coinshift_transactions(
    state: &State,
    rwtxn: &mut RwTxn,
    block_height: u32,
    block_hash: BlockHash,
    rpc_config_getter: Option<&dyn Fn(ParentChainType) -> Option<RpcConfig>>,
) -> Result<(), Error> {
    tracing::debug!(%block_height, "Starting to scan enforcer for coinshift transactions");

    // Get all pending swaps
    let swaps = state.load_all_swaps(rwtxn)?;
    let total_swaps_count = swaps.len();
    tracing::debug!(
        %block_height,
        swap_count = total_swaps_count,
        "Loaded swaps from state, scanning enforcer for matching transactions"
    );

    let mut pending_swaps_count = 0;
    let mut expired_swaps_count = 0;
    let mut scanned_swaps_count = 0;

    // Reversal data for any swaps expired at this height, so a 2WPD disconnect
    // can restore each swap's pre-expiry state and re-lock its outputs.
    let mut expired_swap_reversals: Vec<(SwapId, SwapState, Vec<OutPoint>)> =
        Vec::new();

    for mut swap in swaps {
        // Only process L2 → L1 swaps that are pending or waiting for confirmations
        if !matches!(
            swap.state,
            SwapState::Pending | SwapState::WaitingConfirmations(..)
        ) {
            continue;
        }

        pending_swaps_count += 1;
        let l1_amount_str =
            swap.l1_amount.to_string_in(bitcoin::Denomination::Bitcoin);
        let l1_amount_sats = swap.l1_amount.to_sat();
        tracing::debug!(
            swap_id = %swap.id,
            parent_chain = ?swap.parent_chain,
            l1_recipient_address = ?swap.l1_recipient_address,
            l1_amount_btc = %l1_amount_str,
            l1_amount_sats = %l1_amount_sats,
            swap_state = ?swap.state,
            "Checking swap for matching L1 transactions"
        );

        // Check if swap has expired
        if let Some(expires_at) = swap.expires_at_height
            && block_height >= expires_at
        {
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
            expired_swaps_count += 1;
            continue;
        }

        // For L2 → L1 swaps, we need to check if the L1 transaction exists
        // on the SWAP TARGET CHAIN (swap.parent_chain), NOT the sidechain's mainchain.
        //
        // Example:
        // - Sidechain mainchain: Regtest (for deposits/withdrawals)
        // - Swap target: Signet (for coinshift transactions)
        // - We query Signet for transactions, not Regtest!
        //
        let l1_amount_str =
            swap.l1_amount.to_string_in(bitcoin::Denomination::Bitcoin);
        let l1_amount_sats = swap.l1_amount.to_sat();
        tracing::debug!(
            swap_id = %swap.id,
            parent_chain = ?swap.parent_chain,
            l1_recipient_address = ?swap.l1_recipient_address,
            l1_amount_btc = %l1_amount_str,
            l1_amount_sats = %l1_amount_sats,
            "Scanning enforcer on {:?} for transactions to {} with amount {} BTC",
            swap.parent_chain,
            swap.l1_recipient_address,
            l1_amount_str
        );

        // Swap L1 presence and confirmation count rely on the configured RPC for
        // the swap target chain (swap.parent_chain). If no RPC is configured here,
        // we skip L1 lookup and the swap stays Pending until RPC is set or the user
        // manually updates via update_swap_l1_txid.
        // Query L1 blockchain for matching transactions if RPC config is available.
        // URL is chosen by swap.parent_chain: we look up that chain in l1_rpc_configs.json.
        // If no RPC config exists for this chain, we skip L1 lookup and the swap stays
        // Pending until config is set or the user updates via update_swap_l1_txid.
        let parent_chain_clone = swap.parent_chain;
        if let Some(get_rpc_config) = rpc_config_getter
            && let Some(rpc_config) = get_rpc_config(parent_chain_clone)
        {
            tracing::info!(
                swap_id = %swap.id,
                parent_chain = ?parent_chain_clone,
                l1_recipient = %swap.l1_recipient_address,
                l1_amount_sats = %swap.l1_amount.to_sat(),
                url = %rpc_config.url,
                "Querying L1 for swap"
            );
            match query_and_update_swap(
                state,
                rwtxn,
                &rpc_config,
                &mut swap,
                block_hash,
                block_height,
            ) {
                Ok(updated) => {
                    if updated {
                        tracing::info!(
                            swap_id = %swap.id,
                            l1_txid = ?swap.l1_txid,
                            state = ?swap.state,
                            "Updated swap with L1 transaction"
                        );
                        state.save_swap(rwtxn, &swap)?;
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        swap_id = %swap.id,
                        parent_chain = ?parent_chain_clone,
                        l1_recipient = %swap.l1_recipient_address,
                        url = %rpc_config.url,
                        error = %e,
                        "Failed to query L1 for swap; swap will stay pending until RPC succeeds or l1_txid is set manually"
                    );
                }
            }
        } else {
            tracing::debug!(
                swap_id = %swap.id,
                parent_chain = ?parent_chain_clone,
                "Skipping L1 lookup: no RPC config for this parent chain (swap stays Pending until config is set or l1_txid is set manually)"
            );
        }

        scanned_swaps_count += 1;
    }

    // Record the expiry reversal data so a 2WPD disconnect of this block can
    // restore the pre-expiry swap/lock state (see `disconnect`).
    if !expired_swap_reversals.is_empty() {
        state
            .expired_swaps
            .put(rwtxn, &block_height, &expired_swap_reversals)
            .map_err(DbError::from)?;
    }

    tracing::debug!(
        %block_height,
        total_swaps = total_swaps_count,
        pending_swaps = pending_swaps_count,
        expired_swaps = expired_swaps_count,
        scanned_swaps = scanned_swaps_count,
        "Finished scanning enforcer for coinshift transactions"
    );

    Ok(())
}

/// Reverse the swap expiries that `process_coinshift_transactions` applied at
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
    /// Update swaps from the L1 chains and expire old swaps.
    /// MUST be applied AFTER `connect_header`, and BEFORE withdrawal bundle
    /// construction.
    pub fn connect_swaps(
        &self,
        rwtxn: &mut RwTxn,
        rpc_config_getter: Option<
            &dyn Fn(ParentChainType) -> Option<RpcConfig>,
        >,
    ) -> Result<(), Error> {
        let block_height = self.try_get_height(rwtxn)?.ok_or(Error::NoTip)?;
        let block_hash = self.try_get_tip(rwtxn)?.ok_or(Error::NoTip)?;
        process_coinshift_transactions(
            self,
            rwtxn,
            block_height,
            block_hash,
            rpc_config_getter,
        )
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

    /// Cancel a swap (unlock outputs and mark as cancelled)
    /// Only allowed for Pending swaps (before L1 transaction is detected).
    /// Only the swap creator may cancel; pass `creator` from wallet (None = deny for old records).
    pub fn cancel_swap(
        &self,
        rwtxn: &mut RwTxn,
        swap_id: &SwapId,
        creator: Option<&Address>,
    ) -> Result<(), Error> {
        // Get swap - use get_swap which handles deserialization errors gracefully
        let mut swap = self
            .get_swap(rwtxn, swap_id)?
            .ok_or(Error::SwapNotFound { swap_id: *swap_id })?;

        // Only the creator may cancel
        match &swap.l2_creator_address {
            Some(swap_creator) => {
                let allowed =
                    creator.map(|c| c == swap_creator).unwrap_or(false);
                if !allowed {
                    return Err(Error::SwapNotCreator);
                }
            }
            None => {
                // Old record without creator; deny to avoid allowing cross-user cancel
                return Err(Error::SwapNotCreator);
            }
        }

        // Only allow cancellation for Pending swaps
        if !matches!(swap.state, SwapState::Pending) {
            return Err(Error::InvalidTransaction(format!(
                "Swap {} cannot be cancelled (state: {:?}). Only Pending swaps can be cancelled.",
                swap_id, swap.state
            )));
        }

        // Find and unlock all outputs locked to this swap
        let mut unlocked_count = 0;
        let locked_outputs: Vec<(OutPointKey, SwapId)> = self
            .locked_swap_outputs
            .iter(rwtxn)
            .map_err(DbError::from)?
            .map(|(key, swap_id)| Ok((key, swap_id)))
            .collect()?;

        for (outpoint_key, locked_swap_id) in locked_outputs {
            if locked_swap_id == *swap_id {
                let outpoint: OutPoint = outpoint_key.into();
                self.unlock_output_from_swap(rwtxn, &outpoint)?;
                unlocked_count += 1;
            }
        }

        tracing::info!(
            swap_id = %swap_id,
            unlocked_outputs = %unlocked_count,
            "Cancelling swap and unlocking outputs"
        );

        // Mark swap as cancelled
        swap.state = SwapState::Cancelled;

        // Save updated swap
        self.save_swap(rwtxn, &swap)?;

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

    /// Read the on-chain reservation for a swap, if any.
    pub fn get_swap_reservation(
        &self,
        rotxn: &RoTxn,
        swap_id: &SwapId,
    ) -> Result<Option<SwapReservation>, Error> {
        Ok(self.swap_reservations.try_get(rotxn, swap_id)?)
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

    /// The address entitled to a swap's escrow at `height`, according to block
    /// data alone: the recipient fixed at creation, or the holder of a live
    /// reservation on an open swap.
    ///
    /// Returns `None` for an open swap that is unreserved or whose reservation
    /// has lapsed — nobody may claim it until it is reserved again.
    pub fn entitled_claimer_at(
        &self,
        rotxn: &RoTxn,
        swap: &Swap,
        height: u32,
    ) -> Result<Option<Address>, Error> {
        if let Some(recipient) = swap.l2_recipient {
            return Ok(Some(recipient));
        }
        let Some(reservation) = self.get_swap_reservation(rotxn, &swap.id)?
        else {
            return Ok(None);
        };
        Ok(reservation
            .is_live_at(swap.parent_chain, height)
            .then_some(reservation.claimer))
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

        // Only accept confirmed L1 transactions (consistent with query_and_update_swap)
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
                    TxData::SwapClaim { swap_id, .. } => {
                        let swap_id = SwapId(*swap_id);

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
    use sneed::Env;

    use super::*;
    use crate::types::{
        Address, OutPoint, Output, OutputContent, ParentChainType, Swap,
        SwapDirection, SwapTxId, Transaction, Txid,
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
        let state = State::new(&env).unwrap();
        (dir, env, state)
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
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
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

    fn pre_specified_swap_state() -> (
        temp_dir::TempDir,
        Env,
        State,
        SwapId,
        OutPoint,
        Output,
        Address,
    ) {
        let (dir, env, state) = test_state();
        let recipient = Address([3u8; 20]);
        let creator = Address([5u8; 20]);
        let swap_id = SwapId([8u8; 32]);
        let outpoint = OutPoint::Regular {
            txid: Txid([1u8; 32]),
            vout: 0,
        };
        let locked_output = Output {
            address: recipient,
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
            None,
            Some(recipient),
            sat(50_000),
            "rbtc-recipient".to_string(),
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

        (dir, env, state, swap_id, outpoint, locked_output, recipient)
    }

    /// A claim of a pre-specified swap that pays someone other than the
    /// recipient fixed at creation must be rejected by block validation.
    #[test]
    fn block_validation_rejects_claim_to_wrong_recipient() {
        let (_dir, env, state, swap_id, outpoint, locked_output, _recipient) =
            pre_specified_swap_state();

        let tx = Transaction {
            inputs: vec![(outpoint, [0u8; 32])].into(),
            proof: Default::default(),
            outputs: vec![Output {
                address: Address([4u8; 20]), // attacker, not the recipient
                content: OutputContent::Value(sat(49_000)),
            }]
            .into(),
            data: TxData::SwapClaim {
                swap_id: swap_id.0,
                l2_claimer_address: None,
                proof_data: None,
            },
        };
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "claim paying the wrong recipient should be rejected, got {result:?}"
        );
    }

    /// A claim that does pay the pre-specified recipient and spends the locked
    /// output must still pass block validation.
    #[test]
    fn block_validation_accepts_claim_to_recipient() {
        let (_dir, env, state, swap_id, outpoint, locked_output, recipient) =
            pre_specified_swap_state();

        let tx = Transaction {
            inputs: vec![(outpoint, [0u8; 32])].into(),
            proof: Default::default(),
            outputs: vec![Output {
                address: recipient,
                content: OutputContent::Value(sat(50_000)),
            }]
            .into(),
            data: TxData::SwapClaim {
                swap_id: swap_id.0,
                l2_claimer_address: None,
                proof_data: None,
            },
        };
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
        assert!(
            result.is_ok(),
            "claim paying the recipient should be accepted, got {result:?}"
        );
    }

    /// A claim of a pre-specified swap that pays the recipient less than the
    /// swapped amount must be rejected by block validation; otherwise a claimer
    /// could pay the recipient a token amount and keep the rest of the locked
    /// value.
    #[test]
    fn block_validation_rejects_underpaying_claim() {
        let (_dir, env, state, swap_id, outpoint, locked_output, recipient) =
            pre_specified_swap_state();

        let tx = Transaction {
            inputs: vec![(outpoint, [0u8; 32])].into(),
            proof: Default::default(),
            outputs: vec![
                Output {
                    address: recipient,
                    content: OutputContent::Value(sat(1)),
                },
                Output {
                    address: Address([4u8; 20]), // attacker keeps the rest
                    content: OutputContent::Value(sat(49_999)),
                },
            ]
            .into(),
            data: TxData::SwapClaim {
                swap_id: swap_id.0,
                l2_claimer_address: None,
                proof_data: None,
            },
        };
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "claim underpaying the recipient should be rejected, got {result:?}"
        );
    }

    fn ready_swap_state() -> (
        temp_dir::TempDir,
        Env,
        State,
        SwapId,
        OutPoint,
        Output,
        Address,
    ) {
        let (dir, env, state) = test_state();
        let recipient = Address([6u8; 20]);
        let swap_id = SwapId([11u8; 32]);
        let outpoint = OutPoint::Regular {
            txid: Txid([2u8; 32]),
            vout: 0,
        };
        let locked_output = Output {
            address: recipient,
            content: OutputContent::SwapPending {
                value: sat(50_000),
                swap_id: swap_id.0,
            },
        };
        let mut swap = Swap::new(
            swap_id,
            SwapDirection::L2ToL1,
            ParentChainType::Regtest,
            SwapTxId::Hash32([0u8; 32]),
            None,
            Some(recipient),
            sat(50_000),
            "rbtc-recipient".to_string(),
            sat(40_000),
            0,
            None,
            Some(Address([5u8; 20])),
        );
        swap.state = SwapState::ReadyToClaim;

        let mut rwtxn = env.write_txn().unwrap();
        state.save_swap(&mut rwtxn, &swap).unwrap();
        state
            .lock_output_to_swap(&mut rwtxn, &outpoint, &swap_id)
            .unwrap();
        rwtxn.commit().unwrap();

        (dir, env, state, swap_id, outpoint, locked_output, recipient)
    }

    /// The mempool claim validator must also require the recipient to receive
    /// the full amount, not merely some output.
    #[test]
    fn mempool_claim_rejects_underpayment() {
        let (_dir, env, state, swap_id, outpoint, locked_output, recipient) =
            ready_swap_state();

        let tx = Transaction {
            inputs: vec![(outpoint, [0u8; 32])].into(),
            proof: Default::default(),
            outputs: vec![Output {
                address: recipient,
                content: OutputContent::Value(sat(10_000)),
            }]
            .into(),
            data: TxData::SwapClaim {
                swap_id: swap_id.0,
                l2_claimer_address: None,
                proof_data: None,
            },
        };
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_swap_claim(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "underpaying claim should be rejected by the mempool validator, got {result:?}"
        );
    }

    /// A claim that pays the recipient the full amount passes the mempool
    /// validator.
    #[test]
    fn mempool_claim_accepts_full_payment() {
        let (_dir, env, state, swap_id, outpoint, locked_output, recipient) =
            ready_swap_state();

        let tx = Transaction {
            inputs: vec![(outpoint, [0u8; 32])].into(),
            proof: Default::default(),
            outputs: vec![Output {
                address: recipient,
                content: OutputContent::Value(sat(50_000)),
            }]
            .into(),
            data: TxData::SwapClaim {
                swap_id: swap_id.0,
                l2_claimer_address: None,
                proof_data: None,
            },
        };
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_swap_claim(&state, &rotxn, &tx, &filled);
        assert!(
            result.is_ok(),
            "full-amount claim should pass the mempool validator, got {result:?}"
        );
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

    /// An open swap (`l2_recipient == None`) whose L1 fill has been detected
    /// and which is `ReadyToClaim`. `reservation` is an on-chain `SwapAccept`
    /// binding — `(claimer, accepted_at_height)`.
    fn open_swap_state(
        reservation: Option<(Address, u32)>,
    ) -> (temp_dir::TempDir, Env, State, SwapId, OutPoint, Output) {
        let (dir, env, state) = test_state();
        let creator = Address([5u8; 20]);
        let swap_id = SwapId([12u8; 32]);
        let outpoint = OutPoint::Regular {
            txid: Txid([3u8; 32]),
            vout: 0,
        };
        let locked_output = Output {
            address: creator,
            content: OutputContent::SwapPending {
                value: sat(50_000),
                swap_id: swap_id.0,
            },
        };
        let mut swap = Swap::new(
            swap_id,
            SwapDirection::L2ToL1,
            ParentChainType::Regtest,
            // Non-zero: an L1 fill has been observed for this swap.
            SwapTxId::Hash32([0xaa; 32]),
            None,
            None, // open swap: no recipient fixed at creation
            sat(50_000),
            "rbtc-recipient".to_string(),
            sat(40_000),
            0,
            None,
            Some(creator),
        );
        swap.state = SwapState::ReadyToClaim;

        let mut rwtxn = env.write_txn().unwrap();
        state.save_swap(&mut rwtxn, &swap).unwrap();
        state
            .lock_output_to_swap(&mut rwtxn, &outpoint, &swap_id)
            .unwrap();
        if let Some((claimer, height)) = reservation {
            state
                .reserve_swap(&mut rwtxn, &swap_id, claimer, height)
                .unwrap();
        }
        rwtxn.commit().unwrap();

        (dir, env, state, swap_id, outpoint, locked_output)
    }

    fn open_claim_tx(
        swap_id: SwapId,
        outpoint: OutPoint,
        declared_claimer: Option<Address>,
        paid_to: Address,
        paid: bitcoin::Amount,
    ) -> Transaction {
        Transaction {
            inputs: vec![(outpoint, [0u8; 32])].into(),
            proof: Default::default(),
            outputs: vec![Output {
                address: paid_to,
                content: OutputContent::Value(paid),
            }]
            .into(),
            data: TxData::SwapClaim {
                swap_id: swap_id.0,
                l2_claimer_address: declared_claimer,
                proof_data: None,
            },
        }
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

    /// This is the attack from the bug report: spend an open swap's escrow and
    /// pay yourself. With no reservation on the swap, no address is entitled to
    /// it, so the claim is invalid — on the block path, where it counts.
    #[test]
    fn block_validation_rejects_claim_on_unreserved_open_swap() {
        let (_dir, env, state, swap_id, outpoint, locked_output) =
            open_swap_state(None);
        set_height(&env, &state, 10);
        let attacker = Address([4u8; 20]);

        let tx = open_claim_tx(
            swap_id,
            outpoint,
            Some(attacker),
            attacker,
            sat(50_000),
        );
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "claim on an unreserved open swap must be rejected, got {result:?}"
        );
    }

    /// The same attack against a swap someone else reserved: declaring your own
    /// address no longer helps, because the entitled address comes from the
    /// chain, not from the claim.
    #[test]
    fn block_validation_rejects_claim_paying_attacker_over_reserver() {
        let reserver = Address([7u8; 20]);
        let (_dir, env, state, swap_id, outpoint, locked_output) =
            open_swap_state(Some((reserver, 10)));
        set_height(&env, &state, 12);
        let attacker = Address([4u8; 20]);

        let tx = open_claim_tx(
            swap_id,
            outpoint,
            Some(attacker),
            attacker,
            sat(50_000),
        );
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "claim paying anyone but the reserver must be rejected, got {result:?}"
        );
    }

    /// Paying the reserver a token amount and keeping the rest is the same
    /// theft with an extra output.
    #[test]
    fn block_validation_rejects_claim_underpaying_reserver() {
        let reserver = Address([7u8; 20]);
        let (_dir, env, state, swap_id, outpoint, locked_output) =
            open_swap_state(Some((reserver, 10)));
        set_height(&env, &state, 12);

        let tx =
            open_claim_tx(swap_id, outpoint, Some(reserver), reserver, sat(1));
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "claim underpaying the reserver must be rejected, got {result:?}"
        );
    }

    /// The honest claim: the reserver takes the escrow they paid for on L1.
    #[test]
    fn block_validation_accepts_claim_paying_reserver() {
        let reserver = Address([7u8; 20]);
        let (_dir, env, state, swap_id, outpoint, locked_output) =
            open_swap_state(Some((reserver, 10)));
        set_height(&env, &state, 12);

        let tx = open_claim_tx(
            swap_id,
            outpoint,
            Some(reserver),
            reserver,
            sat(50_000),
        );
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
        assert!(
            result.is_ok(),
            "reserver's claim should pass block validation, got {result:?}"
        );
    }

    /// A claim omitting `l2_claimer_address` entirely still has to pay the
    /// reserver — the field is advisory now, not the source of truth.
    #[test]
    fn block_validation_accepts_claim_paying_reserver_without_declaration() {
        let reserver = Address([7u8; 20]);
        let (_dir, env, state, swap_id, outpoint, locked_output) =
            open_swap_state(Some((reserver, 10)));
        set_height(&env, &state, 12);

        let tx = open_claim_tx(swap_id, outpoint, None, reserver, sat(50_000));
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
        assert!(
            result.is_ok(),
            "undeclared claim paying the reserver should pass, got {result:?}"
        );
    }

    /// Once the reservation lapses the escrow is unassigned again, so the old
    /// reserver cannot claim on the strength of an expired hold.
    #[test]
    fn block_validation_rejects_claim_after_reservation_lapses() {
        let reserver = Address([7u8; 20]);
        let (_dir, env, state, swap_id, outpoint, locked_output) =
            open_swap_state(Some((reserver, 10)));
        let window = ParentChainType::Regtest.accept_expiration_blocks();
        set_height(&env, &state, 10 + window);

        let tx = open_claim_tx(
            swap_id,
            outpoint,
            Some(reserver),
            reserver,
            sat(50_000),
        );
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "claim on a lapsed reservation must be rejected, got {result:?}"
        );
    }

    /// The mempool inherits the consensus rule, so the two paths cannot
    /// disagree about who gets paid.
    #[test]
    fn mempool_rejects_claim_on_unreserved_open_swap() {
        let (_dir, env, state, swap_id, outpoint, locked_output) =
            open_swap_state(None);
        set_height(&env, &state, 10);
        let attacker = Address([4u8; 20]);

        let tx = open_claim_tx(
            swap_id,
            outpoint,
            Some(attacker),
            attacker,
            sat(50_000),
        );
        let filled = FilledTransaction {
            spent_utxos: vec![locked_output],
            transaction: tx.clone(),
        };

        let rotxn = env.read_txn().unwrap();
        let result = validate_swap_claim(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "mempool must reject an unreserved open claim, got {result:?}"
        );
    }

    #[test]
    fn swap_accept_reserves_open_swap() {
        let (_dir, env, state, swap_id, ..) = open_swap_state(None);
        set_height(&env, &state, 10);
        let claimer = Address([7u8; 20]);

        let (tx, filled) = accept_tx(swap_id, claimer, claimer);
        let rotxn = env.read_txn().unwrap();
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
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
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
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
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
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
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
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
        let result = validate_block_transaction(&state, &rotxn, &tx, &filled);
        assert!(
            matches!(result, Err(Error::InvalidTransaction(_))),
            "accepting a pre-specified swap must be rejected, got {result:?}"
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
        let l1_recipient_address = "rbtc-recipient".to_string();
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
}
