# Coinshift: How It Works

**Document status:** Codebase-accurate as of review. Describes the current implementation in this repository.

---

## Overview

Coinshift is a trustless swap system for a BIP300-style sidechain that enables peer-to-peer exchanges between L2 (sidechain) coins and L1 (parent chain) assets. The system currently supports **L2 → L1 swaps** where Alice offers L2 coins in exchange for coins that Bob sends on the sidechain's own mainchain.

---

## Core Architecture

### System Components

```
┌─────────────────────────────────────────────────────────────┐
│ Sidechain Node                                                │
│                                                               │
│ ┌──────────────────────────────────────────────────────────┐  │
│ │ State Management (lib/state/)                            │  │
│ │ - Swap storage (swaps, swaps_by_l1_txid, swaps_by_state,│  │
│ │   swaps_by_recipient, locked_swap_outputs)               │  │
│ │ - Output locking/unlocking                               │  │
│ │ - Transaction validation                                 │  │
│ └──────────────────────────────────────────────────────────┘  │
│                              │                                 │
│                              ▼                                 │
│ ┌──────────────────────────────────────────────────────────┐  │
│ │ Block Processing (lib/state/block.rs)                    │  │
│ │ - SwapCreate: Create swap, lock outputs                  │  │
│ │ - SwapClaim: Verify state, unlock outputs                │  │
│ └──────────────────────────────────────────────────────────┘  │
│                              │                                 │
│                              ▼                                 │
│ ┌──────────────────────────────────────────────────────────┐  │
│ │ L1 Monitoring (lib/node/l1_payment_search.rs)            │  │
│ │ - Background task, not a part of block connection        │  │
│ │ - search_next(): read L1 blocks, update state            │  │
│ └──────────────────────────────────────────────────────────┘  │
│                              │                                 │
│                              ▼                                 │
│ ┌──────────────────────────────────────────────────────────┐  │
│ │ RPC Client (lib/parent_chain_rpc.rs)                      │  │
│ │ - Query swap target chain (Signet, Mainnet, Regtest…)    │  │
│ │ - get_block()                                            │  │
│ │ - get_transaction(), get_transaction_confirmations()     │  │
│ └──────────────────────────────────────────────────────────┘  │
└─────────────────────────────────────────────────────────────┘
                              │
                              ▼
┌─────────────────────────────────────────────────────────────┐
│ Parent Chain (L1) — swap target                              │
│ (the mainchain of the sidechain)                             │
└─────────────────────────────────────────────────────────────┘
```

---

## Complete Swap Flow

### 1. Swap Creation (Alice)

1. **Alice creates swap offer**  
   Alice has L2 coins and wants L1 assets. She calls RPC `create_swap()` with:
   - `l1_recipient_address`: Her L1 address
   - `l1_amount`: Amount of L1 she wants
   - `l2_amount`: Amount of L2 she offers
   - `l2_recipient`: Optional; if set, only that address can claim
   - `required_confirmations`: L1 confirmations needed (defaults by chain)

2. **Swap ID**  
   Deterministic: `SwapId = blake3(l1_addr || l1_amt || l2_sender || l2_recipient)`.  
   Code: `lib/types/swap.rs::SwapId::from_l2_to_l1()`.

3. **SwapCreate transaction**  
   Wallet builds SwapCreate (metadata + locked L2 inputs), signs, broadcasts.  
   Code: `lib/wallet.rs`.

4. **Block processing — SwapCreate**  
   When a block containing SwapCreate is connected:
   - **Validation** (`lib/state/swap.rs::validate_swap_create()`):
     - Computed swap ID matches tx swap ID
     - Swap does not already exist
     - Transaction structure, outputs, no locked inputs (except as allowed), sufficient input value
   - **Output locking** (`lib/state/block.rs`): All outputs of the SwapCreate are locked to the swap; stored in `locked_swap_outputs`.
   - **Storage**: Swap saved via `save_swap()`; indexes updated (`swaps`, `swaps_by_l1_txid`, `swaps_by_state`, `swaps_by_recipient`).
   - Initial state: `SwapState::Pending`.

### 2. L1 payment (Bob)

1. **Bob pays** at least `l1_amount` to Alice's `l1_recipient_address` on the
   sidechain's mainchain. The transaction also has this output:

   ```
   OP_RETURN "CSFT" || swap_id (32 bytes) || l2_claimer_address (20 bytes)
   ```

   `coinshift_app_cli l1-payment-commitment --swap-id <id> --l2-claimer-address <addr>`
   shows the data as hex, for a `"data"` output in `send` or
   `createrawtransaction`. The escrow goes to the committed address. For a
   pre-specified swap, that address must be `l2_recipient`.

2. **Local monitoring.** A node with an L1 RPC config reads each L1 block, up to
   the mainchain parent of the sidechain tip. It finds the payment by its
   commitment, so the L1 node needs no wallet for Alice's address. The node
   records `l1_txid`, `l2_claimer_address` and `SwapState`. Block validation
   does not read these values.

### 3. Reserving an open swap (Bob)

An open swap has no recipient fixed at creation, so Bob must reserve it on-chain
before he pays. Without a reservation, another address can claim the swap first,
or Alice can cancel it, and Bob gets no refund:

```
coinshift_app_cli accept-swap --swap-id <id>
```

This broadcasts `TxData::SwapAccept { swap_id, l2_claimer_address }`. Validation
(`lib/state/swap.rs::validate_swap_accept()`) requires:

- the swap exists, is open (`l2_recipient == None`), and has not expired
- it is unreserved, or its previous reservation has lapsed — first accept wins
- the swap does not expire before the reservation lapses
- the swap requires at most half of the reservation window in L1 confirmations
- the transaction **spends an input owned by `l2_claimer_address`**, which
  proves the reserver controls the address they are reserving for

`connect` writes the reservation to the `swap_reservations` database. While
the reservation is live, Alice cannot cancel, and only a payment that commits to
the reserver can claim. Reservations lapse after
`ParentChainType::accept_expiration_blocks()`.

### 4. Swap Claiming (any node)

1. **A node creates SwapClaim** with an `L1PaymentProof` in
   `proof_data`: the merkle block from `gettxoutproof` and the raw transaction.
   Each node with an L1 RPC config does this when the payment has sufficient
   confirmations, so Bob can be offline. Bob can also call `claim_swap`, and give
   the proof as hex (`--l1-proof`). See `lib/state/l1_proof.rs`.

2. **Validation** (`validate_swap_claim_consensus()`) uses the same rules in the
   mempool and in a block. The anchor is `prev_main_hash` of the L2 header; the
   mempool uses the header of the tip. The rules are:
   - the claim spends an output locked to this swap, and nothing locked to another
   - the L1 block is an ancestor of the anchor, with at least
     `required_confirmations` and at most `max_l1_tx_age_blocks()`
   - the payment is in that L1 block
   - the payment gives at least `l1_amount` to `l1_recipient_address`
   - the payment commits to this `swap_id`
   - if a reservation is live, the payment commits to the reserver
   - the full `l2_amount` reaches the L2 address that the payment commits to
   - `l2_claimer_address` in the claim, if present, is that address

3. **Block processing** (`lib/state/block.rs`): record the `l1_txid` and the
   claimer, unlock the inputs, and mark the swap `Completed`.

### Parent chains

Nodes hold headers only for the sidechain's own mainchain, so `SwapCreate` must
target that chain (`ParentChainType::for_network`): `BTC` on betanet, `Signet` on
signet and `Regtest` on regtest. The recipient address must be valid on it.

### Why the reservation is a separate database

`Swap` is persisted as bincode, a non-self-describing format, and
`State::get_swap` reports a decode failure as `Ok(None)` — a silently missing
swap. Adding a field to the `Swap` record would make every record written by an
earlier version read as "no swap". `swap_reservations` leaves the `Swap` record
byte-identical.

`Swap::state` is node-local before the claim connects. Local monitoring writes
`l1_txid` and `l2_claimer_address` first, and `connect` writes them again from
the proof. Validation does not read them.

---

## Security Checks (Current Implementation)

### Implemented in code

| Check | Status | Where |
|-------|--------|--------|
| **Swap ID verification** | ✅ | `validate_swap_create()`: computed ID must match tx |
| **Swap uniqueness** | ✅ | `validate_swap_create()`: swap must not already exist |
| **Parent chain and L1 address** | ✅ | `validate_swap_create()`: the chain is the sidechain's mainchain, and the recipient address is valid on it |
| **Output locking** | ✅ | SwapCreate locks outputs; only SwapClaim can unlock |
| **Locked-input checks** | ✅ | Non-SwapClaim txs cannot spend locked outputs; SwapClaim must spend only this swap’s locks |
| **L1 payment proof** | ✅ | `validate_swap_claim_consensus()` → `l1_proof::verify()`: L1 block below the anchor, transaction in the block, amount to the recipient, commitment to the swap |
| **Confirmations threshold** | ✅ | Depth below the L2 header's `prev_main_hash` must be ≥ `required_confirmations` and ≤ `max_l1_tx_age_blocks()` |
| **L1 payment uniqueness** | ✅ | The `OP_RETURN` commitment names one `swap_id`; a payment proves at most one swap |
| **Claim payout binding** | ✅ | Full `l2_amount` must reach the address the payment committed to (`l2_recipient` for pre-specified swaps) |
| **Expiration** | ✅ | Swaps can have `expires_at_height`; expired swaps are marked Cancelled |
| **Reservation is controlled by the reserver** | ✅ | `validate_swap_accept()` requires an input owned by `l2_claimer_address` |
| **Local monitoring** | ✅ | Finds a confirmed payment with the commitment through RPC, and sets `SwapState` |

---

## Parent-Chain Payment Confirmation (2WPD and Sidechain)

For **deposits and withdrawals** (two-way peg), the sidechain confirms “payment” on the parent (mainchain) using the following. There is **no** merkle proof of a specific L1 transaction inside a Bitcoin block in this codebase.

### 1. Mainchain header chain (SPV-style)

- Parent (mainchain) blocks are only stored if their **parent** is already in the archive (`lib/archive.rs::put_main_header_info()`).
- Headers are fetched from the CUSF mainchain validator and stored in order, forming a single verified chain.

### 2. Proof-of-work (total work)

- Each mainchain header has `work`; **total work** is accumulated along the chain.
- When syncing with a peer, the node verifies `peer_tip_info.total_work == computed_total_work` from the archive (`lib/net/peer/task.rs`). Tip choice uses total work.

### 3. BMM (merge-mining) verification

- A sidechain block is only considered verified when a **mainchain block** commits to it (`bmm_commitment == sidechain_block_hash`).
- The archive checks: commitment match, `prev_main_hash` consistency, and that the parent sidechain block had a valid BMM commitment in the main ancestry (`lib/archive.rs`).

### 4. Two-way peg data only from verified mainchain blocks

- Deposits and withdrawal-bundle events (submitted/confirmed/failed) are applied only from mainchain blocks that are **already in the archive** on the mainchain path.
- `TwoWayPegData` is built from `archive.main_ancestors()` and `archive.try_get_main_block_info()` (`lib/node/net_task.rs`). Events are not taken from arbitrary or unverified blocks.

### 5. Withdrawal bundle identity (M6id)

- Withdrawal bundle events are matched by M6id so that Submitted/Confirmed/Failed apply to the correct bundle.

### 6. Sidechain block body merkle root

- Used for **sidechain** block validation: `header.merkle_root` must equal `Body::compute_merkle_root(...)` (`lib/state/block.rs`). This is **not** a proof of L1 payment; it ties the sidechain block body to the sidechain header.

### Swaps (L2 → L1)

- A `SwapClaim` proves its L1 payment against the mainchain header chain above.
  See "Swap Claiming" and `lib/state/l1_proof.rs`.
- The L1 RPC finds payments and gives proofs. Validation does not use it.

---

## Data Structures (As in Code)

### Swap (`lib/types/swap.rs`)

```rust
pub struct Swap {
    pub id: SwapId,
    pub direction: SwapDirection,
    pub parent_chain: ParentChainType,
    pub l1_txid: SwapTxId,
    pub required_confirmations: u32,
    pub state: SwapState,
    pub l2_recipient: Option<Address>,
    pub l2_amount: bitcoin::Amount,
    pub l1_recipient_address: Option<String>,
    pub l1_amount: Option<bitcoin::Amount>,
    pub l1_claimer_address: Option<String>,
    pub created_at_height: u32,
    pub expires_at_height: Option<u32>,
    pub l1_txid_validated_at_block_hash: Option<BlockHash>,
    pub l1_txid_validated_at_height: Option<u32>,
}
```

There is **no** `merkle_proof_verified` field in the current struct.

### Databases (`lib/state/mod.rs`)

- **swaps**: `SwapId` → `Swap`
- **swaps_by_l1_txid**: `(ParentChainType, SwapTxId)` → `SwapId` (used for lookups; uniqueness across swaps not enforced on save)
- **swaps_by_state**: `(SwapState, SwapId)` → `()`
- **swaps_by_recipient**: `Address` → `Vec<SwapId>`
- **locked_swap_outputs**: `OutPointKey` → `SwapId`

### Error types (`lib/state/error.rs`)

- Swap-related: `SwapNotFound`, `InvalidTransaction(String)`.
- **No** `L1TransactionAlreadyUsed` variant.

---

## Trust Model (Current)

- **L1 payments:** the mainchain proof of work, as the enforcer validates it, and
  the number of confirmations that the swap creator selects. A reorg deeper than
  that number can remove a payment after the claim connects.
- **L1 RPC:** a wrong RPC can delay a claim. It cannot make a node accept a claim
  without a payment.
- **Consensus rejects:** a claim without a valid proof, a payment that commits to
  another swap, a payment below `l1_amount`, a payout below `l2_amount`, and any
  other transaction that spends a locked output.

---

## Integration Points

| What | Where |
|------|--------|
| Block processing | `lib/state/block.rs` — SwapCreate (lock), SwapClaim (unlock, complete) |
| L1 monitoring | `lib/node/l1_payment_search.rs`, from the background task in `app/app.rs` |
| RPC client | `lib/parent_chain_rpc.rs` (not `bitcoin_rpc.rs` in this repo) |
| Swap validation | `lib/state/swap.rs` — `validate_swap_create`, `validate_swap_claim`, `validate_no_locked_outputs` |
| State persistence | `lib/state/mod.rs` — `save_swap`, `update_swap_l1_txid`, `get_swap_by_l1_txid`, etc. |

---

## Current Limitations

1. **One parent chain.** A swap can target only the sidechain's own mainchain.
2. **Confirmations follow the L2 tip.** They count from the mainchain parent of the
   L2 tip, so a claim can wait for one more sidechain block.
3. **`update_swap_l1_txid` is local.** It records the txid that the node uses to
   get the proof. It does not make a swap claimable.

---

## Summary

- Swap creation, output locking, a deterministic swap ID, expiration and on-chain
  reservations.
- Claims with a proof of the L1 payment, which every node checks.
- Parent-chain 2WPD security: mainchain header chain, PoW, BMM merge-mining, and
  2WPD only from verified mainchain blocks.

This document is intended to match the current codebase and can be updated as features are added or removed.
