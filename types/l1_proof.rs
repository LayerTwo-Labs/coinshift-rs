//! The L1 payment of a swap: its `OP_RETURN` commitment, and the proof that
//! a `TxData::SwapClaim` carries.

use bitcoin::script::Instruction;
use borsh::{BorshDeserialize, BorshSerialize};

use crate::{Address, SwapId};

/// Prefix of the `OP_RETURN` commitment
const COMMITMENT_MAGIC: &[u8; COMMITMENT_MAGIC_LEN] = b"CSFT";

const COMMITMENT_MAGIC_LEN: usize = 4;

const SWAP_ID_LEN: usize = 32;

const ADDRESS_LEN: usize = 20;

/// Length of the data of the `OP_RETURN` commitment
pub const COMMITMENT_LEN: usize =
    COMMITMENT_MAGIC_LEN + SWAP_ID_LEN + ADDRESS_LEN;

pub const PROOF_VERSION: u8 = 0;

/// Serialized in `TxData::SwapClaim::proof_data` with borsh.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct L1PaymentProof {
    pub version: u8,
    /// Consensus-encoded `bitcoin::MerkleBlock`, as `gettxoutproof` returns it
    pub merkle_block: Vec<u8>,
    /// Consensus-encoded payment, as `getrawtransaction` returns it
    pub raw_tx: Vec<u8>,
}

impl L1PaymentProof {
    pub fn new(merkle_block: Vec<u8>, raw_tx: Vec<u8>) -> Self {
        Self {
            version: PROOF_VERSION,
            merkle_block,
            raw_tx,
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        borsh::to_vec(self).expect("L1PaymentProof always serializes")
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, borsh::io::Error> {
        borsh::from_slice(bytes)
    }
}

/// Data of the `OP_RETURN` output that an L1 payment must have to claim
/// `swap_id` for `claimer`
pub fn payment_commitment(swap_id: &SwapId, claimer: &Address) -> Vec<u8> {
    let mut data = Vec::with_capacity(COMMITMENT_LEN);
    data.extend_from_slice(COMMITMENT_MAGIC);
    data.extend_from_slice(&swap_id.0);
    data.extend_from_slice(&claimer.0);
    data
}

/// `OP_RETURN` output script of [`payment_commitment`]
pub fn payment_commitment_script(
    swap_id: &SwapId,
    claimer: &Address,
) -> bitcoin::ScriptBuf {
    let data: [u8; COMMITMENT_LEN] = payment_commitment(swap_id, claimer)
        .try_into()
        .expect("commitment has a fixed length");
    bitcoin::ScriptBuf::new_op_return(data)
}

/// Parse the commitment in an output script
pub fn parse_commitment(script: &bitcoin::Script) -> Option<(SwapId, Address)> {
    if !script.is_op_return() {
        return None;
    }
    let mut instructions = script.instructions();
    match instructions.next() {
        Some(Ok(Instruction::Op(bitcoin::opcodes::all::OP_RETURN))) => {}
        _ => return None,
    }
    let payload = match instructions.next() {
        Some(Ok(Instruction::PushBytes(bytes))) => bytes.as_bytes(),
        _ => return None,
    };
    let payload: &[u8; COMMITMENT_LEN] = payload.try_into().ok()?;
    let (magic, payload) =
        payload.split_first_chunk::<COMMITMENT_MAGIC_LEN>()?;
    if magic != COMMITMENT_MAGIC {
        return None;
    }
    let (swap_id, claimer) = payload.split_first_chunk::<SWAP_ID_LEN>()?;
    let claimer: &[u8; ADDRESS_LEN] = claimer.try_into().ok()?;
    Some((SwapId(*swap_id), Address(*claimer)))
}

/// First commitment in the outputs of `tx`
pub fn find_commitment(tx: &bitcoin::Transaction) -> Option<(SwapId, Address)> {
    tx.output
        .iter()
        .find_map(|out| parse_commitment(&out.script_pubkey))
}
