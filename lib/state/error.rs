use std::path::PathBuf;

use sneed::{db::error as db, env::error as env, rwtxn::error as rwtxn};
use thiserror::Error;
use transitive::Transitive;

use crate::types::{
    Address, AmountOverflowError, AmountUnderflowError, BlockHash,
    ComputeMerkleRootError, M6id, MerkleRoot, OutPoint, SwapId, Txid,
    UtreexoError, Version, WithdrawalBundleError, authorization,
};

#[derive(Debug, Error)]
#[error("utxo {outpoint} doesn't exist")]
pub struct NoUtxo {
    pub outpoint: OutPoint,
}

/// Reasons to reject a `TxData::SwapAccept`
#[derive(Debug, Error)]
pub enum InvalidSwapAccept {
    #[error(
        "swap {swap_id} expires at height {swap_expires_at}, before a \
         reservation ends at height {reservation_expires_at}"
    )]
    ExpiresBeforeReservation {
        reservation_expires_at: u32,
        swap_expires_at: u32,
        swap_id: SwapId,
    },
    #[error(
        "swap {swap_id} requires {required} L1 confirmations, but a \
         reservation leaves time for {max}"
    )]
    TooManyConfirmations {
        max: u32,
        required: u32,
        swap_id: SwapId,
    },
}

/// Reasons to reject a `TxData::SwapCancel`
#[derive(Debug, Error)]
pub enum InvalidSwapCancel {
    #[error("swap {swap_id} is already cancelled")]
    AlreadyCancelled { swap_id: SwapId },
    #[error("swap {swap_id} is already claimed")]
    Claimed { swap_id: SwapId },
    #[error("escrow output {outpoint} of swap {swap_id} is not unspent")]
    EscrowNotSpent { outpoint: OutPoint, swap_id: SwapId },
    #[error(
        "escrow output {outpoint} of swap {swap_id} does not pay the creator"
    )]
    EscrowNotToCreator { outpoint: OutPoint, swap_id: SwapId },
    #[error("swap {swap_id} expired at height {expires_at}")]
    Expired { expires_at: u32, swap_id: SwapId },
    #[error("input {outpoint} is locked to another swap {locked_swap_id}")]
    LockedToOtherSwap {
        locked_swap_id: SwapId,
        outpoint: OutPoint,
    },
    #[error("swap {swap_id} has no creator address")]
    NoCreator { swap_id: SwapId },
    #[error("swap {swap_id} has a fixed recipient")]
    PreSpecified { swap_id: SwapId },
    #[error("swap {swap_id} is reserved for {claimer}")]
    Reserved { claimer: Address, swap_id: SwapId },
}

#[derive(Debug, Error)]
#[error("pending withdrawal bundle {0} unknown in withdrawal_bundles")]
#[repr(transparent)]
pub struct PendingWithdrawalBundleUnknown(pub M6id);

#[allow(clippy::duplicated_attributes)]
#[derive(Debug, Error, Transitive)]
#[transitive(
    from(db::Delete, db::Error),
    from(db::Put, db::Error),
    from(db::TryGet, db::Error)
)]
pub enum ConnectWithdrawalBundleSubmitted {
    #[error(
        "confirmed withdrawal bundle {} resubmitted in {}",
        .m6id,
        .event_block_hash,
    )]
    ConfirmedResubmitted {
        event_block_hash: bitcoin::BlockHash,
        m6id: M6id,
    },
    #[error(transparent)]
    Db(Box<db::Error>),
    #[error(
        "dropped withdrawal bundle {0} marked as pending in withdrawal_bundles"
    )]
    DroppedPending(M6id),
    #[error(transparent)]
    NoUtxo(#[from] NoUtxo),
    #[error(transparent)]
    PendingWithdrawalBundleUnknown(#[from] PendingWithdrawalBundleUnknown),
    #[error(
        "withdrawal bundle {} submitted in {} resubmitted in {}",
        m6id,
        submitted_block_height,
        event_block_hash
    )]
    Resubmitted {
        event_block_hash: bitcoin::BlockHash,
        m6id: M6id,
        submitted_block_height: u32,
    },
    #[error(
        "unknown confirmed withdrawal bundle {} marked as failed in {}",
        .m6id,
        .failed_block_height,
    )]
    UnknownConfirmedFailed {
        m6id: M6id,
        failed_block_height: u32,
    },
    #[error(
        "unknown withdrawal bundle {} marked as dropped in {}",
        .m6id,
        .dropped_block_height,
    )]
    UnknownDropped {
        m6id: M6id,
        dropped_block_height: u32,
    },
    #[error(
        "unknown withdrawal bundle {} marked as pending in {}",
        .m6id,
        .pending_block_height,
    )]
    UnknownPending {
        m6id: M6id,
        pending_block_height: u32,
    },
}

impl From<db::Error> for ConnectWithdrawalBundleSubmitted {
    fn from(err: db::Error) -> Self {
        Self::Db(Box::new(err))
    }
}

#[derive(Debug, Error)]
pub enum ImmatureOutPoint {
    #[error("immature coinbase outpoint")]
    Coinbase,
    #[error("immature deposit outpoint")]
    Deposit,
}

#[derive(Debug, Error)]
pub enum InvalidHeader {
    #[error("expected block hash {expected}, but computed {computed}")]
    BlockHash {
        expected: BlockHash,
        computed: BlockHash,
    },
    #[error(
        "expected previous sidechain block hash {expected:?}, but received {received:?}"
    )]
    PrevSideHash {
        expected: Option<BlockHash>,
        received: Option<BlockHash>,
    },
}

#[allow(clippy::duplicated_attributes)]
#[derive(Debug, Error, Transitive)]
#[transitive(from(db::Clear, db::Error))]
#[transitive(from(db::Delete, db::Error))]
#[transitive(from(db::Error, sneed::Error))]
#[transitive(from(db::Get, db::Error))]
#[transitive(from(db::IterInit, db::Error))]
#[transitive(from(db::IterItem, db::Error))]
#[transitive(from(db::Last, db::Error))]
#[transitive(from(db::Put, db::Error))]
#[transitive(from(db::TryGet, db::Error))]
#[transitive(from(env::CreateDb, env::Error))]
#[transitive(from(env::Error, sneed::Error))]
#[transitive(from(env::WriteTxn, env::Error))]
#[transitive(from(rwtxn::Commit, rwtxn::Error))]
#[transitive(from(rwtxn::Error, sneed::Error))]
pub enum Error {
    #[error("failed to verify authorization")]
    Authorization(#[from] authorization::Error),
    #[error(transparent)]
    AmountOverflow(#[from] AmountOverflowError),
    #[error(transparent)]
    AmountUnderflow(#[from] AmountUnderflowError),
    #[error("body too large")]
    BodyTooLarge,
    #[error(transparent)]
    BorshSerialize(borsh::io::Error),
    #[error(transparent)]
    ConnectWithdrawalBundleSubmitted(#[from] ConnectWithdrawalBundleSubmitted),
    #[error(transparent)]
    ComputeMerkleRoot(#[from] ComputeMerkleRootError),
    #[error(transparent)]
    Db(#[from] sneed::Error),
    #[error(transparent)]
    ImmatureOutPoint(#[from] ImmatureOutPoint),
    #[error(
        "Incompatible DB version ({}). Please clear the DB (`{}`) and re-sync",
        .version,
        .db_path.display()
    )]
    IncompatibleVersion { version: Version, db_path: PathBuf },
    #[error(
        "invalid body: expected merkle root {expected}, but computed {computed}"
    )]
    InvalidBody {
        expected: MerkleRoot,
        computed: MerkleRoot,
    },
    #[error("invalid header: {0}")]
    InvalidHeader(InvalidHeader),
    #[error("deposit block doesn't exist")]
    NoDepositBlock,
    #[error("total fees less than coinbase value")]
    NotEnoughFees,
    #[error("no tip")]
    NoTip,
    #[error("stxo {outpoint} doesn't exist")]
    NoStxo { outpoint: OutPoint },
    #[error("value in is less than value out")]
    NotEnoughValueIn,
    #[error(transparent)]
    NoUtxo(#[from] NoUtxo),
    #[error("Withdrawal bundle event block doesn't exist")]
    NoWithdrawalBundleEventBlock,
    #[error(transparent)]
    PendingWithdrawalBundleUnknown(#[from] PendingWithdrawalBundleUnknown),
    #[error(transparent)]
    Utreexo(#[from] UtreexoError),
    #[error("Utreexo proof verification failed for tx {txid}")]
    UtreexoProofFailed { txid: Txid },
    #[error("Computed Utreexo roots do not match the header roots")]
    UtreexoRootsMismatch,
    #[error("utxo double spent")]
    UtxoDoubleSpent,
    #[error(
        "Computed Utxo hash ({}) for input ({}) does not match input hash ({})",
        const_hex::encode(.computed),
        .outpoint,
        const_hex::encode(.input_hash),
    )]
    UtxoHashMismatch {
        computed: crate::types::Hash,
        outpoint: OutPoint,
        input_hash: crate::types::Hash,
    },
    #[error("too many sigops")]
    TooManySigops,
    #[error(
        "protocol would be insolvent after confirming unexpected withdrawal bundle {} in {}; bundle outpoints already spent",
        .m6id,
        .event_block_hash,
    )]
    UnexpectedWithdrawalBundleConfirmed {
        event_block_hash: bitcoin::BlockHash,
        m6id: M6id,
    },
    #[error("Unknown withdrawal bundle: {m6id}")]
    UnknownWithdrawalBundle { m6id: M6id },
    #[error(
        "Unknown withdrawal bundle confirmed in {event_block_hash}: {m6id}"
    )]
    UnknownWithdrawalBundleConfirmed {
        event_block_hash: bitcoin::BlockHash,
        m6id: M6id,
    },
    #[error(
        "Unknown confirmed withdrawal bundle reconfirmed in {event_block_hash}: {m6id}"
    )]
    UnknownWithdrawalBundleReconfirmed {
        event_block_hash: bitcoin::BlockHash,
        m6id: M6id,
    },
    #[error("wrong public key for address")]
    WrongPubKeyForAddress,
    #[error(transparent)]
    WithdrawalBundle(#[from] WithdrawalBundleError),
    #[error("swap {swap_id} is accepted or cancelled twice in one body")]
    SwapAcceptedOrCancelledTwice { swap_id: SwapId },
    #[error("Swap not found: {swap_id}")]
    SwapNotFound { swap_id: SwapId },
    #[error("SwapClaim carries no L1 payment proof")]
    MissingL1Proof,
    #[error(
        "swap {swap_id} is reserved for {reserved_for}, but the L1 payment \
         commits to {claimer}"
    )]
    SwapClaimNotReserver {
        claimer: Address,
        reserved_for: Address,
        swap_id: SwapId,
    },
    #[error(transparent)]
    L1Proof(#[from] super::l1_proof::Error),
    #[error("Only the swap creator can cancel or delete this swap")]
    SwapNotCreator,
    #[error(transparent)]
    InvalidSwapAccept(#[from] InvalidSwapAccept),
    #[error(transparent)]
    InvalidSwapCancel(#[from] InvalidSwapCancel),
    #[error("Invalid transaction: {0}")]
    InvalidTransaction(String),
    #[error(
        "L1 txid already used by another swap: {existing_swap_id} (requested for {swap_id})"
    )]
    L1TxidAlreadyUsed {
        swap_id: SwapId,
        existing_swap_id: SwapId,
    },
    #[error(transparent)]
    ParentChainRpc(#[from] crate::parent_chain_rpc::Error),
}
