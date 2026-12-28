use std::borrow::Borrow;

use bitcoin::amount::CheckedSum;
use borsh::{self, BorshDeserialize, BorshSerialize};
use rustreexo::accumulator::proof::Proof as UtreexoProof;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::{
    address::Address,
    authorization::Authorization,
    error,
    hashes::{
        Hash, InputsMerkleRoot, M6id, OutputsMerkleRoot, TxMerkleRoot, Txid,
        hash_with_scratch_buffer,
    },
    schema,
    swap::ParentChainType,
};

pub mod inputs;
pub use inputs::Inputs;
pub mod outpoint;
pub use outpoint::{OutPoint, OutPointKey};
pub mod output;
pub use output::{
    Content as OutputContent, Output, Pointed as PointedOutput,
    PointedOutputRef,
};
pub mod outputs;
pub use outputs::Outputs;

pub trait GetAddress {
    fn get_address(&self) -> Address;
}

pub trait GetValue {
    fn get_value(&self) -> bitcoin::Amount;
}

/// Transaction data for different transaction types
#[derive(
    BorshSerialize,
    BorshDeserialize,
    Clone,
    Debug,
    Default,
    Deserialize,
    Eq,
    PartialEq,
    Serialize,
)]
pub enum TxData {
    /// Regular transaction (no special data)
    #[default]
    Regular,
    /// Swap creation transaction
    SwapCreate {
        swap_id: [u8; 32],
        parent_chain: ParentChainType,
        l1_txid_bytes: Vec<u8>,
        required_confirmations: u32,
        /// L2 recipient address. None means open swap (anyone can fill)
        l2_recipient: Option<Address>,
        l2_amount: u64,
        l1_recipient_address: String,
        l1_amount: u64,
    },
    /// Swap claim transaction
    SwapClaim {
        swap_id: [u8; 32],
        /// L2 address of the claimer (required for open swaps)
        l2_claimer_address: Option<Address>,
        proof_data: Option<Vec<u8>>,
    },
    /// Reserve an open swap for a claimer, on-chain, *before* they pay on L1.
    ///
    /// This is what makes an open swap claimable safely: it records which L2
    /// address is entitled to the escrow in block data every node can see,
    /// rather than in node-local state. The ordering matters — the reservation
    /// must precede the L1 payment, so that there is nothing to front-run. An
    /// attacker who reserves first has only reserved it; they still cannot
    /// claim without paying on L1, the honest filler sees the reservation and
    /// does not pay, and the reservation lapses.
    ///
    /// Must be appended last: borsh encodes the variant index, so inserting
    /// above would renumber `SwapCreate` / `SwapClaim`.
    SwapAccept {
        swap_id: [u8; 32],
        /// L2 address that will be entitled to claim. The transaction must
        /// spend an input owned by this address, which proves control of it.
        l2_claimer_address: Address,
    },
}

// Manual ToSchema implementation for TxData
impl utoipa::ToSchema for TxData {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("TxData")
    }
}

impl utoipa::PartialSchema for TxData {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::Schema> {
        utoipa::openapi::RefOr::T(utoipa::openapi::Schema::Object(
            utoipa::openapi::Object::with_type(utoipa::openapi::Type::String),
        ))
    }
}

/// Reference to a tx input.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize, ToSchema,
)]
pub enum InPoint {
    /// Transaction input
    Regular {
        txid: Txid,
        // index of the spend in the inputs to spend_tx
        vin: u32,
    },
    // Created by mainchain withdrawals
    Withdrawal {
        m6id: M6id,
    },
}

#[derive(
    BorshSerialize, Clone, Debug, Default, Deserialize, Serialize, ToSchema,
)]
pub struct Transaction {
    #[schema(value_type = Vec<(OutPoint, String)>)]
    pub inputs: Inputs<(OutPoint, Hash)>,
    /// Utreexo proof for inputs
    #[borsh(skip)]
    #[schema(value_type = schema::UtreexoProof)]
    pub proof: UtreexoProof,
    pub outputs: Outputs,
    /// Transaction data (swap operations, etc.)
    pub data: TxData,
}

impl Transaction {
    pub fn txid(&self) -> Txid {
        hash_with_scratch_buffer(self).into()
    }

    /// Canonical encoding as bytes. The canonical encoding is used for hashing,
    /// but other encodings may be used at eg. networking, rpc levels.
    pub fn canonical_bytes(&self) -> borsh::io::Result<Vec<u8>> {
        borsh::to_vec(&self)
    }

    /// Canonical size in bytes. The canonical encoding is used for hashing,
    /// but other encodings may be used at eg. networking, rpc levels.
    #[inline(always)]
    pub fn canonical_size(&self) -> borsh::io::Result<u64> {
        borsh::object_length(self).map(|size| size as u64)
    }

    /// The outputs this transaction creates, each with its outpoint
    pub fn outputs_by_outpoint(
        &self,
    ) -> impl Iterator<Item = (OutPoint, Output)> + '_ {
        let txid = self.txid();
        self.outputs.iter().enumerate().map(move |(vout, output)| {
            (
                OutPoint::Regular {
                    txid,
                    vout: vout as u32,
                },
                output.clone(),
            )
        })
    }

    pub(crate) fn compute_merkle_root(
        &self,
    ) -> Result<TxMerkleRoot, outputs::error::ComputeMerkleRoot> {
        let Self {
            inputs,
            proof: _,
            outputs,
            data,
        } = self;
        // Borsh encoding for hashing
        #[derive(BorshSerialize)]
        struct HashComponents {
            inputs_commitment: InputsMerkleRoot,
            outputs_commitment: OutputsMerkleRoot,
            data_commitment: Hash,
        }
        let res = hash_with_scratch_buffer(&HashComponents {
            inputs_commitment: inputs.compute_merkle_root(),
            outputs_commitment: outputs.compute_merkle_root()?,
            data_commitment: hash_with_scratch_buffer(data),
        });
        Ok(res.into())
    }
}

/// Representation of a spent output
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct SpentOutput {
    pub output: Output,
    pub inpoint: InPoint,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilledTransaction {
    pub transaction: Transaction,
    pub spent_utxos: Vec<Output>,
}

impl FilledTransaction {
    pub fn get_value_in(
        &self,
    ) -> Result<bitcoin::Amount, error::AmountOverflow> {
        self.spent_utxos
            .iter()
            .map(GetValue::get_value)
            .checked_sum()
            .ok_or(error::AmountOverflow)
    }

    pub fn get_value_out(
        &self,
    ) -> Result<bitcoin::Amount, error::AmountOverflow> {
        self.transaction
            .outputs
            .iter()
            .map(GetValue::get_value)
            .checked_sum()
            .ok_or(error::AmountOverflow)
    }

    pub fn get_fee(&self) -> Result<bitcoin::Amount, error::ComputeFee> {
        let value_in = self
            .get_value_in()
            .map_err(error::ComputeFee::ValueInOverflow)?;
        let value_out = self
            .get_value_out()
            .map_err(error::ComputeFee::ValueOutOverflow)?;
        if value_in < value_out {
            Err(error::ComputeFee::Underfunded)
        } else {
            Ok(value_in - value_out)
        }
    }

    pub fn inputs(
        &self,
    ) -> impl DoubleEndedIterator<Item = (&OutPoint, &Hash, &Output)> {
        self.transaction.inputs.iter().zip(&self.spent_utxos).map(
            |((outpoint, utxo_hash), output)| (outpoint, utxo_hash, output),
        )
    }
}

#[derive(BorshSerialize, Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct Authorized<T> {
    pub transaction: T,
    /// Authorizations are called witnesses in Bitcoin.
    pub authorizations: Vec<Authorization>,
}

pub type AuthorizedTransaction<T = Transaction> = Authorized<T>;

impl<T> Borrow<T> for Authorized<T> {
    fn borrow(&self) -> &T {
        &self.transaction
    }
}

impl From<Authorized<FilledTransaction>> for AuthorizedTransaction {
    fn from(tx: Authorized<FilledTransaction>) -> Self {
        Self {
            transaction: tx.transaction.transaction,
            authorizations: tx.authorizations,
        }
    }
}

#[cfg(test)]
mod test {
    use crate::{
        address::Address,
        transaction::{
            FilledTransaction, GetValue, Output, OutputContent, Outputs,
            Transaction,
        },
    };

    // a withdrawal output must be funded for both its payout and its mainchain
    // fee, since both leave the treasury
    #[test]
    fn withdrawal_value_includes_main_fee() {
        let value = bitcoin::Amount::from_sat(1000);
        let main_fee = bitcoin::Amount::from_sat(300);
        let main_address = "1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2"
            .parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
            .unwrap();
        let withdrawal = Output {
            address: Address::ALL_ZEROS,
            content: OutputContent::Withdrawal {
                value,
                main_fee,
                main_address,
            },
        };
        assert_eq!(withdrawal.get_value(), value + main_fee);

        let value_output = |amount| Output {
            address: Address::ALL_ZEROS,
            content: OutputContent::Value(amount),
        };
        let withdrawal_tx = |funding| FilledTransaction {
            transaction: Transaction {
                outputs: Outputs(vec![withdrawal.clone()]),
                ..Default::default()
            },
            spent_utxos: vec![value_output(funding)],
        };

        // inputs covering only the payout are insufficient
        assert!(withdrawal_tx(value).get_fee().is_err());
        // inputs covering payout plus mainchain fee fully fund it
        assert_eq!(
            withdrawal_tx(value + main_fee).get_fee().unwrap(),
            bitcoin::Amount::ZERO
        );
    }
}
