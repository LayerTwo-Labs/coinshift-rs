//! Sidechain state as of the current sidechain tip

use std::collections::{HashMap, HashSet};

use fallible_iterator::FallibleIterator as _;
use heed::types::SerdeBincode;
use sneed::{
    DatabaseUnique, RoTxn, RwTxn, UnitKey,
    db::error::{self as db_error, Error as DbError},
    env::Error as EnvError,
    rwtxn::Error as RwTxnError,
};

use crate::{
    types::{
        Accumulator, AccumulatorDiff, Address, AmountOverflowError,
        AmountUnderflowError, Authorized, AuthorizedTransaction, BlockHash,
        BlockIndexEvents, Body, Coinbase, CoinbaseTxid, FilledTransaction,
        GetAddress, GetValue, Header, InPoint, M6id, MerkleRoot, Network,
        OutPoint, OutPointKey, Output, ParentChainType, PointedOutput,
        PointedOutputRef, SpentOutput, Swap, SwapId, SwapReservation,
        SwapState, SwapTxId, Transaction, TxData, UtreexoNodeHash,
        UtreexoProof, VERSION, Version, WithdrawalBundle,
        WithdrawalBundleStatus,
        authorization::{self, BatchVerificationContext},
        proto::mainchain::{BlockHeaderInfo, TwoWayPegData},
        state::WithdrawalBundleInfo,
        transaction::outpoint::{COINBASE_MATURITY, DEPOSIT_MATURITY},
    },
    util::Watchable,
};

mod block;
mod error;
pub mod l1_proof;
mod rollback;
mod swap;
mod two_way_peg_data;

pub use error::Error;
use rollback::RollBack;
pub use swap::accepted_or_cancelled_swap;

/// Gap (in sidechain blocks) between an unsuccessful withdrawal bundle
/// (one that failed, or a stale pending bundle that was dropped without
/// being submitted) and the construction of the next bundle.
/// Also used as the submission timeout for pending bundles.
pub const WITHDRAWAL_BUNDLE_FAILURE_GAP: u32 = 4;

/// Diagnostic information about a swap entry in the database
#[derive(Debug, Clone)]
pub struct SwapDiagnostic {
    pub swap_id: SwapId,
    /// Whether the swap entry exists in the database
    pub exists: bool,
    /// Whether the swap data is corrupted (cannot be deserialized)
    pub corrupted: bool,
    /// Whether the swap can be successfully deserialized
    pub can_deserialize: bool,
    /// The swap data if it can be deserialized
    pub swap: Option<Swap>,
    /// Error message if there was an issue
    pub error: Option<String>,
}

/// Reversal record for a single swap expired during a block connect: the
/// swap's id, its state immediately before expiry, and the outputs the expiry
/// unlocked.
pub type ExpiredSwapReversal = (SwapId, SwapState, Vec<OutPoint>);

/// Prevalidated block data containing computed values from validation
/// to avoid redundant computation during connection
#[derive(Clone, Debug)]
pub struct PrevalidatedBlock {
    pub filled_transactions: Vec<FilledTransaction>,
    pub computed_merkle_root: MerkleRoot,
    pub total_fees: bitcoin::Amount,
    pub coinbase_value: bitcoin::Amount,
    /// Precomputed next height to avoid DB read in write txn
    pub next_height: u32,
    pub accumulator_diff: crate::types::AccumulatorDiff,
}

#[derive(Clone)]
pub struct State {
    /// Coin movements that no block body carries, keyed by the height of the
    /// block that applied them
    block_index_events:
        DatabaseUnique<SerdeBincode<u32>, SerdeBincode<BlockIndexEvents>>,
    /// Sidechain heights for each coinbase txid
    pub coinbase_height:
        DatabaseUnique<SerdeBincode<CoinbaseTxid>, SerdeBincode<u32>>,
    /// deposit blocks and the height at which they were applied, keyed sequentially
    pub deposit_blocks: DatabaseUnique<
        SerdeBincode<u32>,
        SerdeBincode<(bitcoin::BlockHash, u32)>,
    >,
    /// Mainchain heights for each deposit txid
    pub deposit_mainchain_height:
        DatabaseUnique<SerdeBincode<bitcoin::Txid>, SerdeBincode<u32>>,
    /// Dropped pending withdrawal bundles (most recent last)
    dropped_withdrawal_bundles:
        DatabaseUnique<UnitKey, SerdeBincode<RollBack<M6id>>>,
    /// Current height
    height: DatabaseUnique<UnitKey, SerdeBincode<u32>>,
    /// Latest failed (known) withdrawal bundle
    latest_failed_withdrawal_bundle:
        DatabaseUnique<UnitKey, SerdeBincode<RollBack<M6id>>>,
    /// Pending withdrawal bundle. MUST exist in withdrawal_bundles
    pub pending_withdrawal_bundle: DatabaseUnique<UnitKey, SerdeBincode<M6id>>,
    pub stxos: DatabaseUnique<OutPointKey, SerdeBincode<SpentOutput>>,
    /// Current tip
    tip: DatabaseUnique<UnitKey, SerdeBincode<BlockHash>>,
    pub utreexo_accumulator: DatabaseUnique<UnitKey, SerdeBincode<Accumulator>>,
    pub utxos: DatabaseUnique<OutPointKey, SerdeBincode<Output>>,
    _version: DatabaseUnique<UnitKey, SerdeBincode<Version>>,
    /// withdrawal bundle event blocks and the height at which they were applied, keyed sequentially
    pub withdrawal_bundle_event_blocks: DatabaseUnique<
        SerdeBincode<u32>,
        SerdeBincode<(bitcoin::BlockHash, u32)>,
    >,
    /// Withdrawal bundles and their status.
    /// Some withdrawal bundles may be unknown.
    /// in which case they are `None`.
    withdrawal_bundles: DatabaseUnique<
        SerdeBincode<M6id>,
        SerdeBincode<(WithdrawalBundleInfo, RollBack<WithdrawalBundleStatus>)>,
    >,
    /// All swaps
    pub swaps: DatabaseUnique<SerdeBincode<SwapId>, SerdeBincode<Swap>>,
    /// Lookup swap by parent chain and L1 transaction ID
    pub swaps_by_l1_txid: DatabaseUnique<
        SerdeBincode<(ParentChainType, SwapTxId)>,
        SerdeBincode<SwapId>,
    >,
    /// Lookup all swaps for a recipient address
    pub swaps_by_recipient:
        DatabaseUnique<SerdeBincode<Address>, SerdeBincode<Vec<SwapId>>>,
    /// Tracks which outputs are locked to which swap
    pub locked_swap_outputs: DatabaseUnique<OutPointKey, SerdeBincode<SwapId>>,
    /// Reversal data for swap expiries applied during block connect, keyed by
    /// the block height. For each swap expired at that height, records its
    /// state before expiry and the outputs that were unlocked, so a disconnect
    /// can restore the pre-expiry (locked + non-`Cancelled`) state.
    pub expired_swaps: DatabaseUnique<
        SerdeBincode<u32>,
        SerdeBincode<Vec<ExpiredSwapReversal>>,
    >,
    /// On-chain reservations of open swaps, from `TxData::SwapAccept`.
    ///
    /// Consensus state: written only by block connect/disconnect and rebuilt by
    /// `reconstruct_swaps`. A reservation keeps a second claimer from an L1
    /// payment for the same swap; it does not decide who gets the escrow.
    pub swap_reservations:
        DatabaseUnique<SerdeBincode<SwapId>, SerdeBincode<SwapReservation>>,
    /// Mainchain headers. `Archive` writes this table.
    main_header_infos: DatabaseUnique<
        SerdeBincode<bitcoin::BlockHash>,
        SerdeBincode<BlockHeaderInfo>,
    >,
    /// Sidechain headers. `Archive` writes this table.
    headers: DatabaseUnique<SerdeBincode<BlockHash>, SerdeBincode<Header>>,
    network: Network,
}

impl State {
    pub const NUM_DBS: u32 = 23;

    pub fn new<Tls>(
        env: &sneed::Env<Tls>,
        network: Network,
    ) -> Result<Self, Error> {
        let mut rwtxn = env.write_txn().map_err(EnvError::from)?;
        let block_index_events =
            DatabaseUnique::create(env, &mut rwtxn, "block_index_events")
                .map_err(EnvError::from)?;
        let coinbase_height =
            DatabaseUnique::create(env, &mut rwtxn, "coinbase_height")
                .map_err(EnvError::from)?;
        let deposit_blocks =
            DatabaseUnique::create(env, &mut rwtxn, "deposit_blocks")
                .map_err(EnvError::from)?;
        let deposit_mainchain_height =
            DatabaseUnique::create(env, &mut rwtxn, "deposit_mainchain_height")
                .map_err(EnvError::from)?;
        let dropped_withdrawal_bundles = DatabaseUnique::create(
            env,
            &mut rwtxn,
            "dropped_withdrawal_bundles",
        )
        .map_err(EnvError::from)?;
        let height = DatabaseUnique::create(env, &mut rwtxn, "height")
            .map_err(EnvError::from)?;
        let latest_failed_withdrawal_bundle = DatabaseUnique::create(
            env,
            &mut rwtxn,
            "latest_failed_withdrawal_bundle",
        )
        .map_err(EnvError::from)?;
        let pending_withdrawal_bundle = DatabaseUnique::create(
            env,
            &mut rwtxn,
            "pending_withdrawal_bundle",
        )
        .map_err(EnvError::from)?;
        let stxos = DatabaseUnique::create(env, &mut rwtxn, "stxos")
            .map_err(EnvError::from)?;
        let tip = DatabaseUnique::create(env, &mut rwtxn, "tip")
            .map_err(EnvError::from)?;
        let utreexo_accumulator =
            DatabaseUnique::create(env, &mut rwtxn, "utreexo_accumulator")
                .map_err(EnvError::from)?;
        let utxos = DatabaseUnique::create(env, &mut rwtxn, "utxos")
            .map_err(EnvError::from)?;
        let version = DatabaseUnique::create(env, &mut rwtxn, "state_version")
            .map_err(EnvError::from)?;
        match version.try_get(&rwtxn, &())? {
            Some(db_version)
                if db_version
                    < Version {
                        major: 0,
                        minor: 19,
                        patch: 0,
                    } =>
            {
                return Err(Error::IncompatibleVersion {
                    version: db_version,
                    db_path: env.path().to_path_buf(),
                });
            }
            Some(_) => (),
            None => version.put(&mut rwtxn, &(), &*VERSION)?,
        };
        let withdrawal_bundle_event_blocks = DatabaseUnique::create(
            env,
            &mut rwtxn,
            "withdrawal_bundle_event_blocks",
        )
        .map_err(EnvError::from)?;
        let withdrawal_bundles =
            DatabaseUnique::create(env, &mut rwtxn, "withdrawal_bundles")
                .map_err(EnvError::from)?;
        let swaps = DatabaseUnique::create(env, &mut rwtxn, "swaps")
            .map_err(EnvError::from)?;
        let swap_reservations =
            DatabaseUnique::create(env, &mut rwtxn, "swap_reservations")
                .map_err(EnvError::from)?;
        let swaps_by_l1_txid =
            DatabaseUnique::create(env, &mut rwtxn, "swaps_by_l1_txid")
                .map_err(EnvError::from)?;
        let swaps_by_recipient =
            DatabaseUnique::create(env, &mut rwtxn, "swaps_by_recipient")
                .map_err(EnvError::from)?;
        let locked_swap_outputs =
            DatabaseUnique::create(env, &mut rwtxn, "locked_swap_outputs")
                .map_err(EnvError::from)?;
        let expired_swaps =
            DatabaseUnique::create(env, &mut rwtxn, "expired_swaps")
                .map_err(EnvError::from)?;
        let main_header_infos =
            DatabaseUnique::create(env, &mut rwtxn, "main_header_infos")
                .map_err(EnvError::from)?;
        let headers = DatabaseUnique::create(env, &mut rwtxn, "headers")
            .map_err(EnvError::from)?;
        rwtxn.commit().map_err(RwTxnError::from)?;
        Ok(Self {
            block_index_events,
            coinbase_height,
            deposit_blocks,
            deposit_mainchain_height,
            dropped_withdrawal_bundles,
            height,
            latest_failed_withdrawal_bundle,
            pending_withdrawal_bundle,
            stxos,
            tip,
            utreexo_accumulator,
            utxos,
            _version: version,
            withdrawal_bundle_event_blocks,
            withdrawal_bundles,
            swaps,
            swaps_by_l1_txid,
            swaps_by_recipient,
            locked_swap_outputs,
            expired_swaps,
            swap_reservations,
            main_header_infos,
            headers,
            network,
        })
    }

    /// Coin movements that the block at `height` applied outside its body
    pub fn get_block_index_events(
        &self,
        rotxn: &RoTxn,
        height: u32,
    ) -> Result<BlockIndexEvents, Error> {
        let events = self
            .block_index_events
            .try_get(rotxn, &height)?
            .unwrap_or_default();
        Ok(events)
    }

    /// Add `events` after the events already stored for the block at
    /// `height`
    pub(crate) fn record_block_index_events(
        &self,
        rwtxn: &mut RwTxn,
        height: u32,
        events: BlockIndexEvents,
    ) -> Result<(), Error> {
        if events.is_empty() {
            return Ok(());
        }
        let mut stored = self.get_block_index_events(rwtxn, height)?;
        stored.extend(events);
        self.block_index_events.put(rwtxn, &height, &stored)?;
        Ok(())
    }

    /// Delete the events stored for the block at `height`
    pub(crate) fn delete_block_index_events(
        &self,
        rwtxn: &mut RwTxn,
        height: u32,
    ) -> Result<(), Error> {
        self.block_index_events.delete(rwtxn, &height)?;
        Ok(())
    }

    /// `prev_main_hash` of the tip's header, if there is a tip
    pub(in crate::state) fn try_get_tip_prev_main_hash(
        &self,
        rotxn: &RoTxn,
    ) -> Result<Option<bitcoin::BlockHash>, Error> {
        let Some(tip) = self.try_get_tip(rotxn)? else {
            return Ok(None);
        };
        let header = self.headers.try_get(rotxn, &tip)?;
        Ok(header.map(|header| header.prev_main_hash))
    }

    /// The chain that swaps must target
    pub fn swap_parent_chain(&self) -> ParentChainType {
        ParentChainType::for_network(self.network)
    }

    /// Check an L1 payment proof for `swap` with the headers that this node
    /// holds. The confirmations count from `anchor`.
    pub(in crate::state) fn verify_l1_payment_proof(
        &self,
        rotxn: &RoTxn,
        proof: &[u8],
        swap: &Swap,
        anchor: bitcoin::BlockHash,
    ) -> Result<l1_proof::VerifiedL1Payment, Error> {
        struct View<'a>(&'a State, &'a RoTxn<'a>);
        impl l1_proof::MainchainView for View<'_> {
            fn main_header_info(
                &self,
                block_hash: &bitcoin::BlockHash,
            ) -> Result<Option<BlockHeaderInfo>, Error> {
                Ok(self.0.main_header_infos.try_get(self.1, block_hash)?)
            }
        }
        l1_proof::verify(
            proof,
            swap,
            anchor,
            self.swap_parent_chain(),
            &View(self, rotxn),
        )
    }

    /// Check an L1 payment proof for `swap`, with confirmations that count
    /// from the `prev_main_hash` of the tip
    pub fn verify_l1_payment_proof_at_tip(
        &self,
        rotxn: &RoTxn,
        proof: &[u8],
        swap: &Swap,
    ) -> Result<l1_proof::VerifiedL1Payment, Error> {
        let anchor = self
            .try_get_tip_prev_main_hash(rotxn)?
            .ok_or(Error::NoTip)?;
        self.verify_l1_payment_proof(rotxn, proof, swap, anchor)
    }

    pub fn try_get_tip(
        &self,
        rotxn: &RoTxn,
    ) -> Result<Option<BlockHash>, Error> {
        let tip = self.tip.try_get(rotxn, &())?;
        Ok(tip)
    }

    pub fn try_get_height(&self, rotxn: &RoTxn) -> Result<Option<u32>, Error> {
        let height = self.height.try_get(rotxn, &())?;
        Ok(height)
    }

    pub fn get_stxos_by_addresses(
        &self,
        rotxn: &RoTxn,
        addresses: &HashSet<Address>,
    ) -> Result<HashMap<OutPoint, SpentOutput>, db_error::Iter> {
        let stxos: HashMap<OutPoint, _> = self
            .stxos
            .iter(rotxn)?
            .filter_map(|(key, output)| {
                if addresses.contains(&output.output.address) {
                    Ok(Some((key.into(), output)))
                } else {
                    Ok(None)
                }
            })
            .collect()?;
        Ok(stxos)
    }

    pub fn get_utxos(
        &self,
        rotxn: &RoTxn,
    ) -> Result<HashMap<OutPoint, Output>, db_error::Iter> {
        let utxos: HashMap<OutPoint, Output> = self
            .utxos
            .iter(rotxn)?
            .map(|(key, output)| Ok((key.into(), output)))
            .collect()?;
        Ok(utxos)
    }

    pub fn get_utxos_by_addresses(
        &self,
        rotxn: &RoTxn,
        addresses: &HashSet<Address>,
    ) -> Result<HashMap<OutPoint, Output>, db_error::Iter> {
        let utxos: HashMap<OutPoint, Output> = self
            .utxos
            .iter(rotxn)?
            .filter(|(_, output)| Ok(addresses.contains(&output.address)))
            .map(|(key, output)| Ok((key.into(), output)))
            .collect()?;
        Ok(utxos)
    }

    /// Get the latest failed withdrawal bundle, and the height at which it failed
    pub fn get_latest_failed_withdrawal_bundle(
        &self,
        rotxn: &RoTxn,
    ) -> Result<Option<(u32, M6id)>, db_error::TryGet> {
        let Some(latest_failed_m6id) =
            self.latest_failed_withdrawal_bundle.try_get(rotxn, &())?
        else {
            return Ok(None);
        };
        let latest_failed_m6id = latest_failed_m6id.latest().value;
        let (_bundle, bundle_status) = self.withdrawal_bundles.try_get(rotxn, &latest_failed_m6id)?
            .unwrap_or_else(||
                panic!("Inconsistent DBs: latest failed m6id {latest_failed_m6id} should exist in withdrawal_bundles")
            );
        let failed_height = bundle_status
            .iter()
            .rev()
            .find_map(|status| match status.value {
                WithdrawalBundleStatus::Failed => Some(status.height),
                WithdrawalBundleStatus::Confirmed
                | WithdrawalBundleStatus::Dropped
                | WithdrawalBundleStatus::Pending
                | WithdrawalBundleStatus::Submitted
                | WithdrawalBundleStatus::SubmittedUnexpected => None,
            })
            .unwrap_or_else(|| {
                panic!("missing failure status for {latest_failed_m6id}")
            });
        Ok(Some((failed_height, latest_failed_m6id)))
    }

    pub fn try_get_withdrawal_bundle(
        &self,
        rotxn: &RoTxn,
        m6id: &M6id,
    ) -> Result<
        Option<(WithdrawalBundleInfo, WithdrawalBundleStatus)>,
        db_error::TryGet,
    > {
        let Some((bundle_info, bundle_status)) =
            self.withdrawal_bundles.try_get(rotxn, m6id)?
        else {
            return Ok(None);
        };
        Ok(Some((bundle_info, bundle_status.latest().value)))
    }

    /// Get the current Utreexo accumulator
    pub fn get_accumulator(&self, rotxn: &RoTxn) -> Result<Accumulator, Error> {
        let accumulator = self
            .utreexo_accumulator
            .try_get(rotxn, &())
            .map_err(DbError::from)?
            .unwrap_or_default();
        Ok(accumulator)
    }

    /// Regenerate utreexo proof for a tx.
    ///
    /// An input that `unconfirmed` answers has no leaf in the accumulator, so
    /// it is not a proof target. The transaction that made it proves it.
    pub fn regenerate_proof(
        &self,
        rotxn: &RoTxn,
        unconfirmed: &HashMap<OutPoint, Output>,
        tx: &mut Transaction,
    ) -> Result<(), Error> {
        let accumulator = self.get_accumulator(rotxn)?;
        let targets: Vec<_> = tx
            .inputs
            .iter()
            .filter(|(outpoint, _)| !unconfirmed.contains_key(outpoint))
            .map(|(_, utxo_hash)| utxo_hash.into())
            .collect();
        tx.proof = accumulator.prove(&targets)?;
        Ok(())
    }

    /// Get a Utreexo proof for the provided utxos
    pub fn get_utreexo_proof<'a, Utxos>(
        &self,
        rotxn: &RoTxn,
        utxos: Utxos,
    ) -> Result<UtreexoProof, Error>
    where
        Utxos: IntoIterator<Item = &'a PointedOutput>,
    {
        let accumulator = self.get_accumulator(rotxn)?;
        let targets: Vec<UtreexoNodeHash> =
            utxos.into_iter().map(UtreexoNodeHash::from).collect();
        let proof = accumulator.prove(&targets)?;
        Ok(proof)
    }

    /// Fill a transaction with the outputs it spends.
    ///
    /// `unconfirmed` holds the outputs of transactions that the chain does not
    /// carry yet: the earlier transactions of a block body, or the ancestors a
    /// mempool holds. Pass an empty map to read the confirmed set alone.
    fn fill_transaction(
        &self,
        rotxn: &RoTxn,
        unconfirmed: &HashMap<OutPoint, Output>,
        transaction: &Transaction,
    ) -> Result<FilledTransaction, Error> {
        let mut spent_utxos = Vec::with_capacity(transaction.inputs.len());
        for (outpoint, _) in &transaction.inputs {
            let key = OutPointKey::from(outpoint);
            let utxo = match self.utxos.try_get(rotxn, &key)? {
                Some(utxo) => utxo,
                None => {
                    let utxo = unconfirmed.get(outpoint).cloned().ok_or(
                        error::NoUtxo {
                            outpoint: *outpoint,
                        },
                    )?;
                    let () = swap::validate_unconfirmed_spend(outpoint, &utxo)?;
                    utxo
                }
            };
            spent_utxos.push(utxo);
        }
        Ok(FilledTransaction {
            spent_utxos,
            transaction: transaction.clone(),
        })
    }

    pub fn fill_authorized_transaction(
        &self,
        rotxn: &RoTxn,
        unconfirmed: &HashMap<OutPoint, Output>,
        transaction: AuthorizedTransaction,
    ) -> Result<Authorized<FilledTransaction>, Error> {
        let filled_tx = self.fill_transaction(
            rotxn,
            unconfirmed,
            &transaction.transaction,
        )?;
        let authorizations = transaction.authorizations;
        Ok(Authorized {
            transaction: filled_tx,
            authorizations,
        })
    }

    /// Get pending withdrawal bundle and block height
    pub fn try_get_pending_withdrawal_bundle(
        &self,
        rotxn: &RoTxn,
    ) -> Result<Option<(WithdrawalBundle, u32)>, Error> {
        let Some(m6id) = self.pending_withdrawal_bundle.try_get(rotxn, &())?
        else {
            return Ok(None);
        };
        let (bundle_info, bundle_status) =
            self.withdrawal_bundles.get(rotxn, &m6id)?;
        let bundle = match bundle_info {
            WithdrawalBundleInfo::Known(bundle) => bundle,
            WithdrawalBundleInfo::Unknown
            | WithdrawalBundleInfo::UnknownConfirmed { spend_utxos: _ } => {
                return Err(error::PendingWithdrawalBundleUnknown(m6id).into());
            }
        };
        let height = bundle_status.latest().height;
        Ok(Some((bundle, height)))
    }

    fn validate_utxo_hashes(
        transaction: &FilledTransaction,
    ) -> Result<(), Error> {
        for (outpoint, utxo_hash, output) in transaction.inputs() {
            let outpoint = *outpoint;
            let utxo_hash = *utxo_hash;
            let computed_utxo_hash =
                crate::types::hash(&PointedOutputRef { outpoint, output });
            if utxo_hash != computed_utxo_hash {
                return Err(Error::UtxoHashMismatch {
                    computed: computed_utxo_hash,
                    outpoint,
                    input_hash: utxo_hash,
                });
            }
        }
        Ok(())
    }

    fn validate_tx_input_maturity(
        &self,
        rotxn: &RoTxn,
        main_height: u32,
        outpoint: &OutPoint,
    ) -> Result<(), Error> {
        match outpoint {
            OutPoint::Coinbase { txid, vout: _ } => {
                let coinbase_height = self.coinbase_height.get(rotxn, txid)?;
                let spend_height =
                    self.try_get_height(rotxn)?.map_or(0, |height| height + 1);
                if let Some(height_diff) =
                    spend_height.checked_sub(coinbase_height)
                    && height_diff >= COINBASE_MATURITY
                {
                    Ok(())
                } else {
                    Err(error::ImmatureOutPoint::Coinbase.into())
                }
            }
            OutPoint::Deposit(bitcoin::OutPoint { txid, vout: _ }) => {
                let deposit_height =
                    self.deposit_mainchain_height.get(rotxn, txid)?;
                if let Some(height_diff) =
                    main_height.checked_sub(deposit_height)
                    && height_diff >= DEPOSIT_MATURITY
                {
                    Ok(())
                } else {
                    Err(error::ImmatureOutPoint::Deposit.into())
                }
            }
            OutPoint::Regular { .. }
            | OutPoint::UnsuccessfulWithdrawal { .. } => Ok(()),
        }
    }

    pub fn validate_filled_transaction(
        &self,
        rotxn: &RoTxn,
        main_height: u32,
        transaction: &FilledTransaction,
    ) -> Result<bitcoin::Amount, Error> {
        let () = Self::validate_utxo_hashes(transaction)?;
        let mut value_in = bitcoin::Amount::ZERO;
        let mut value_out = bitcoin::Amount::ZERO;
        for (outpoint, _, utxo) in transaction.inputs() {
            let () =
                self.validate_tx_input_maturity(rotxn, main_height, outpoint)?;
            value_in = value_in
                .checked_add(utxo.get_value())
                .ok_or(AmountOverflowError)?;
        }
        for output in &transaction.transaction.outputs {
            value_out = value_out
                .checked_add(output.get_value())
                .ok_or(AmountOverflowError)?;
        }
        if value_out > value_in {
            return Err(Error::NotEnoughValueIn);
        }
        value_in
            .checked_sub(value_out)
            .ok_or_else(|| AmountUnderflowError.into())
    }

    pub fn validate_transaction(
        &self,
        rotxn: &RoTxn,
        batch_verification_ctxt: &BatchVerificationContext,
        main_height: u32,
        unconfirmed: &HashMap<OutPoint, Output>,
        transaction: &AuthorizedTransaction,
    ) -> Result<bitcoin::Amount, Error> {
        let filled_transaction = self.fill_transaction(
            rotxn,
            unconfirmed,
            &transaction.transaction,
        )?;
        let () = swap::validate_mempool_transaction(
            self,
            rotxn,
            &transaction.transaction,
            &filled_transaction,
        )?;
        let is_swap_claim =
            matches!(transaction.transaction.data, TxData::SwapClaim { .. });
        for (authorization, spent_utxo) in transaction
            .authorizations
            .iter()
            .zip(filled_transaction.spent_utxos.iter())
        {
            // A SwapPending input of a SwapClaim belongs to the swap creator
            // but the claimer spends it. `validate_swap_claim` checks the
            // claim, so the address check does not apply to that input.
            if is_swap_claim && spent_utxo.content.is_swap_pending() {
                continue;
            }
            if authorization.get_address() != spent_utxo.address {
                return Err(Error::WrongPubKeyForAddress);
            }
        }
        let () = authorization::verify_authorized_transaction(
            batch_verification_ctxt,
            transaction,
        )?;
        let fee = self.validate_filled_transaction(
            rotxn,
            main_height,
            &filled_transaction,
        )?;
        Ok(fee)
    }

    const LIMIT_GROWTH_EXPONENT: f64 = 1.04;

    pub fn body_sigops_limit(height: u32) -> usize {
        // Starting body size limit is 8MB = 8 * 1024 * 1024 B
        // 2 input 2 output transaction is 392 B
        // 2 * ceil(8 * 1024 * 1024 B / 392 B) = 42800
        const START: usize = 42800;
        let month = height / (6 * 24 * 30);
        if month < 120 {
            (START as f64 * Self::LIMIT_GROWTH_EXPONENT.powi(month as i32))
                .floor() as usize
        } else {
            // 1.04 ** 120 = 110.6625
            // So we are rounding up.
            START * 111
        }
    }

    // in bytes
    pub fn body_size_limit(height: u32) -> usize {
        // 8MB starting body size limit.
        const START: usize = 8 * 1024 * 1024;
        let month = height / (6 * 24 * 30);
        if month < 120 {
            (START as f64 * Self::LIMIT_GROWTH_EXPONENT.powi(month as i32))
                .floor() as usize
        } else {
            // 1.04 ** 120 = 110.6625
            // So we are rounding up.
            START * 111
        }
    }

    pub fn get_last_deposit_block_hash(
        &self,
        rotxn: &RoTxn,
    ) -> Result<Option<bitcoin::BlockHash>, Error> {
        let block_hash = self
            .deposit_blocks
            .last(rotxn)
            .map_err(DbError::from)?
            .map(|(_, (block_hash, _))| block_hash);
        Ok(block_hash)
    }

    pub fn get_last_withdrawal_bundle_event_block_hash(
        &self,
        rotxn: &RoTxn,
    ) -> Result<Option<bitcoin::BlockHash>, Error> {
        let block_hash = self
            .withdrawal_bundle_event_blocks
            .last(rotxn)
            .map_err(DbError::from)?
            .map(|(_, (block_hash, _))| block_hash);
        Ok(block_hash)
    }

    /// Get total sidechain wealth in Bitcoin
    pub fn sidechain_wealth(
        &self,
        rotxn: &RoTxn,
    ) -> Result<bitcoin::Amount, Error> {
        // Outpoints that bring value into the sidechain: mainchain
        // deposits, and outputs recreated from unsuccessful withdrawal
        // bundles, which re-enter the sidechain's accounting there.
        fn is_inflow_outpoint(outpoint: &OutPoint) -> bool {
            matches!(
                outpoint,
                OutPoint::Deposit(_) | OutPoint::UnsuccessfulWithdrawal { .. }
            )
        }
        let mut total_inflow_utxo_value = bitcoin::Amount::ZERO;
        self.utxos
            .iter(rotxn)
            .map_err(DbError::from)?
            .map_err(|err| DbError::from(err).into())
            .for_each(|(outpoint_key, output)| {
                let outpoint: OutPoint = outpoint_key.into();
                if is_inflow_outpoint(&outpoint) {
                    total_inflow_utxo_value = total_inflow_utxo_value
                        .checked_add(output.get_value())
                        .ok_or(AmountOverflowError)?;
                }
                Ok::<_, Error>(())
            })?;
        let mut total_inflow_stxo_value = bitcoin::Amount::ZERO;
        let mut total_withdrawal_stxo_value = bitcoin::Amount::ZERO;
        self.stxos
            .iter(rotxn)
            .map_err(DbError::from)?
            .map_err(|err| DbError::from(err).into())
            .for_each(|(outpoint_key, spent_output)| {
                let outpoint: OutPoint = outpoint_key.into();
                if is_inflow_outpoint(&outpoint) {
                    total_inflow_stxo_value = total_inflow_stxo_value
                        .checked_add(spent_output.output.get_value())
                        .ok_or(AmountOverflowError)?;
                }
                if let InPoint::Withdrawal { .. } = spent_output.inpoint {
                    total_withdrawal_stxo_value = total_withdrawal_stxo_value
                        .checked_add(spent_output.output.get_value())
                        .ok_or(AmountOverflowError)?;
                }
                Ok::<_, Error>(())
            })?;

        let total_wealth: bitcoin::Amount = total_inflow_utxo_value
            .checked_add(total_inflow_stxo_value)
            .ok_or(AmountOverflowError)?
            .checked_sub(total_withdrawal_stxo_value)
            .ok_or(AmountOverflowError)?;
        Ok(total_wealth)
    }

    #[inline(always)]
    pub fn validate_block(
        &self,
        rotxn: &RoTxn,
        batch_verification_ctxt: &BatchVerificationContext,
        header: &Header,
        prev_main_height: u32,
        body: &Body,
    ) -> Result<(bitcoin::Amount, MerkleRoot), Error> {
        block::validate(
            batch_verification_ctxt,
            self,
            rotxn,
            header,
            prev_main_height,
            body,
        )
    }

    #[inline(always)]
    pub fn connect_block(
        &self,
        rwtxn: &mut RwTxn,
        header: &Header,
        body: &Body,
    ) -> Result<MerkleRoot, Error> {
        block::connect(self, rwtxn, header, body)
    }

    /// Prevalidate a block under a read transaction, computing values reused on connect.
    #[inline(always)]
    pub fn prevalidate_block(
        &self,
        rotxn: &RoTxn,
        batch_verification_ctxt: &BatchVerificationContext,
        header: &Header,
        prev_main_height: u32,
        body: &Body,
    ) -> Result<PrevalidatedBlock, Error> {
        block::prevalidate(
            batch_verification_ctxt,
            self,
            rotxn,
            header,
            prev_main_height,
            body,
        )
    }

    /// Connect a block using prevalidated data to avoid recomputation.
    #[inline(always)]
    pub fn connect_prevalidated_block(
        &self,
        rwtxn: &mut RwTxn,
        header: &Header,
        body: &Body,
        prevalidated: PrevalidatedBlock,
    ) -> Result<MerkleRoot, Error> {
        block::connect_prevalidated(self, rwtxn, header, body, prevalidated)
    }

    /// Convenience: prevalidate then connect using the same write
    /// transaction, in production order: the block's transactions, then
    /// the header, then withdrawal bundle construction.
    /// 2WPD events MUST be connected BEFORE calling this function.
    pub fn apply_block(
        &self,
        rwtxn: &mut RwTxn,
        batch_verification_ctxt: &BatchVerificationContext,
        header: &Header,
        prev_main_height: u32,
        body: &Body,
    ) -> Result<(), Error> {
        let pre = self.prevalidate_block(
            rwtxn,
            batch_verification_ctxt,
            header,
            prev_main_height,
            body,
        )?;
        let _: MerkleRoot =
            self.connect_prevalidated_block(rwtxn, header, body, pre)?;
        let () = self.connect_header(rwtxn, header)?;
        let () = self.maybe_create_withdrawal_bundle(rwtxn)?;
        Ok(())
    }

    /// Connect a block header: update the tip, height, and coinbase
    /// height.
    /// MUST be applied AFTER the block's transactions, and BEFORE
    /// withdrawal bundle construction.
    pub fn connect_header(
        &self,
        rwtxn: &mut RwTxn,
        header: &Header,
    ) -> Result<(), Error> {
        block::connect_header(self, rwtxn, header)
    }

    /// Disconnect the tip block's body (txs and coinbase).
    /// The tip, height, and coinbase height are NOT rolled back here;
    /// see `disconnect_tip_header`.
    pub fn disconnect_tip_body(
        &self,
        rwtxn: &mut RwTxn,
        header: &Header,
        body: &Body,
    ) -> Result<(), Error> {
        block::disconnect_tip_body(self, rwtxn, header, body)
    }

    /// Disconnect the tip block's header: roll back the coinbase
    /// height, tip, and height.
    /// MUST be applied AFTER disconnecting the block's transactions and
    /// 2WPD.
    pub fn disconnect_tip_header(
        &self,
        rwtxn: &mut RwTxn,
        header: &Header,
    ) -> Result<(), Error> {
        block::disconnect_tip_header(self, rwtxn, header)
    }

    /// Connect 2WPD events (deposits, withdrawal bundle events, and
    /// dropping stale pending bundles).
    /// MUST be applied BEFORE the block's transactions.
    pub fn connect_two_way_peg_data(
        &self,
        rwtxn: &mut RwTxn,
        two_way_peg_data: &TwoWayPegData,
    ) -> Result<(), Error> {
        two_way_peg_data::connect(self, rwtxn, two_way_peg_data)
    }

    /// Disconnect 2WPD events.
    /// MUST be applied AFTER disconnecting the block's transactions.
    pub fn disconnect_two_way_peg_data(
        &self,
        rwtxn: &mut RwTxn,
        two_way_peg_data: &TwoWayPegData,
    ) -> Result<(), Error> {
        two_way_peg_data::disconnect(self, rwtxn, two_way_peg_data)
    }

    /// Construct a new pending withdrawal bundle if due, spending the
    /// selected withdrawal outputs.
    /// MUST be applied AFTER the block's transactions.
    pub fn maybe_create_withdrawal_bundle(
        &self,
        rwtxn: &mut RwTxn,
    ) -> Result<(), Error> {
        two_way_peg_data::maybe_create_withdrawal_bundle(self, rwtxn)
    }

    /// Undo a withdrawal bundle constructed at the current height,
    /// unspending its selected outputs.
    /// MUST be applied BEFORE disconnecting the block's transactions.
    pub fn disconnect_withdrawal_bundle_creation(
        &self,
        rwtxn: &mut RwTxn,
    ) -> Result<(), Error> {
        two_way_peg_data::disconnect_withdrawal_bundle_creation(self, rwtxn)
    }

    /// Simulate withdrawal bundle construction at `block_height`:
    /// compute the accumulator diff that constructing a new bundle
    /// would produce, from the current UTXO set, the block's
    /// transactions, and coinbase.
    /// Read-only; used to compute header roots, which commit to the
    /// post-events + post-txs + post-construction accumulator.
    pub fn simulate_withdrawal_bundle_construction(
        &self,
        rotxn: &RoTxn,
        block_height: u32,
        filled_transactions: &[FilledTransaction],
        coinbase: &Coinbase,
        coinbase_txid: CoinbaseTxid,
    ) -> Result<AccumulatorDiff, Error> {
        two_way_peg_data::simulate_withdrawal_bundle_construction(
            self,
            rotxn,
            block_height,
            filled_transactions,
            coinbase,
            coinbase_txid,
        )
    }

    /// Check whether a stale pending bundle would be dropped while
    /// connecting 2WPD events at `block_height`.
    pub fn stale_pending_bundle_drop_due(
        &self,
        rotxn: &RoTxn,
        block_height: u32,
    ) -> Result<bool, Error> {
        let Some((_bundle, pending_height)) =
            self.try_get_pending_withdrawal_bundle(rotxn)?
        else {
            return Ok(false);
        };
        Ok(block_height - pending_height >= WITHDRAWAL_BUNDLE_FAILURE_GAP)
    }
}

impl Watchable<()> for State {
    type WatchStream = tokio_stream::wrappers::WatchStream<()>;

    /// Get a signal that notifies whenever the tip changes
    fn watch(&self) -> Self::WatchStream {
        tokio_stream::wrappers::WatchStream::new(self.tip.watch().clone())
    }
}

#[cfg(test)]
mod test {
    use crate::{
        state::State,
        types::{
            Address, Header, InPoint, MerkleRoot, Network, OutPoint,
            OutPointKey, Output, OutputContent, SpentOutput,
        },
    };

    fn temp_dir(test_name: &str) -> anyhow::Result<temp_dir::TempDir> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let res = temp_dir::TempDir::with_prefix(format!(
            "coinshift-{test_name}-{}-{nanos}",
            std::process::id()
        ))?;
        Ok(res)
    }

    // open a fresh state-backed env in a unique temp dir
    pub fn temp_env(
        test_name: &str,
    ) -> anyhow::Result<(temp_dir::TempDir, sneed::Env)> {
        let temp_dir = temp_dir(test_name)?;
        let mut opts = heed::EnvOpenOptions::new();
        opts.map_size(64 * 1024 * 1024).max_dbs(State::NUM_DBS);
        let env = unsafe { sneed::Env::open(&opts, temp_dir.path()) }?;
        Ok((temp_dir, env))
    }

    pub fn fresh_state(
        test_name: &str,
    ) -> anyhow::Result<(temp_dir::TempDir, sneed::Env, State)> {
        let (temp_dir, env) = temp_env(test_name)?;
        let state = State::new(&env, Network::Regtest)?;
        Ok((temp_dir, env, state))
    }

    /// Create a value output
    pub fn value_output(addr: Address, sats: u64) -> Output {
        Output {
            address: addr,
            content: OutputContent::Value(bitcoin::Amount::from_sat(sats)),
        }
    }

    #[test]
    fn sidechain_wealth() -> anyhow::Result<()> {
        use std::str::FromStr;

        use bitcoin::hashes::Hash as _;

        let (_temp_dir, env, state) = fresh_state("sidechain-wealth")?;
        {
            let mut rwtxn = env.write_txn()?;

            // One unspent DEPOSIT UTXO: 50 sats.
            let deposit_utxo_op = OutPoint::Deposit(bitcoin::OutPoint {
                txid: bitcoin::Txid::from_str(
                    "0000000000000000000000000000000000000000000000000000000000000001",
                )?,
                vout: 0,
            });
            state.utxos.put(
                &mut rwtxn,
                &OutPointKey::from(&deposit_utxo_op),
                &value_output(Address::ALL_ZEROS, 50),
            )?;

            // Two spent DEPOSIT STXOs: 100 + 100 sats.
            for (i, sats) in [(2u8, 100u64), (3u8, 100u64)] {
                let op = OutPoint::Deposit(bitcoin::OutPoint {
                    txid: bitcoin::Txid::from_byte_array([i; 32]),
                    vout: 0,
                });
                let stxo = SpentOutput {
                    output: value_output(Address::ALL_ZEROS, sats),
                    inpoint: InPoint::Regular {
                        txid: [i; 32].into(),
                        vin: 0,
                    },
                };
                state
                    .stxos
                    .put(&mut rwtxn, &OutPointKey::from(&op), &stxo)?;
            }

            // Two WITHDRAWAL STXOs: 10 + 10 sats
            for (i, sats) in [(4u8, 10u64), (5u8, 10u64)] {
                let op = OutPoint::Regular {
                    txid: [i; 32].into(),
                    vout: 0,
                };
                let stxo = SpentOutput {
                    output: value_output(Address::ALL_ZEROS, sats),
                    inpoint: InPoint::Withdrawal {
                        m6id: crate::types::M6id(
                            bitcoin::Txid::from_byte_array([i; 32]),
                        ),
                    },
                };
                state
                    .stxos
                    .put(&mut rwtxn, &OutPointKey::from(&op), &stxo)?;
            }

            rwtxn.commit()?;
        }

        let rotxn = env.read_txn()?;
        let sidechain_wealth = state.sidechain_wealth(&rotxn)?;

        // Correct value: deposit UTXO 50 + deposit STXOs 200 - withdrawal
        // STXOs 20 = 230 sats.
        let expected_sidechain_wealth = bitcoin::Amount::from_sat(230);
        anyhow::ensure!(
            sidechain_wealth == expected_sidechain_wealth,
            "Expected sidechain wealth ({}), but computed ({})",
            expected_sidechain_wealth,
            sidechain_wealth,
        );
        Ok(())
    }

    #[test]
    fn state_reads_headers_written_by_archive() -> anyhow::Result<()> {
        use bitcoin::hashes::Hash as _;

        use crate::{
            archive::Archive,
            types::{
                NonZeroBitcoinBlockHash, proto::mainchain::BlockHeaderInfo,
            },
        };

        let temp_dir = temp_dir("headers-written-by-archive")?;
        let mut opts = heed::EnvOpenOptions::new();
        opts.map_size(64 * 1024 * 1024)
            .max_dbs(State::NUM_DBS + Archive::NUM_DBS);
        let env = unsafe { sneed::Env::open(&opts, temp_dir.path()) }?;
        let state = State::new(&env, Network::Regtest)?;
        let archive = Archive::new(&env)?;
        let main_block_hash = bitcoin::BlockHash::from_byte_array([1; 32]);
        let header_info = BlockHeaderInfo {
            block_hash: NonZeroBitcoinBlockHash::new(main_block_hash)
                .ok_or_else(|| anyhow::anyhow!("zero block hash"))?,
            prev_block_hash: bitcoin::BlockHash::all_zeros(),
            height: 0,
            work: bitcoin::Work::from_be_bytes([0; 32]),
        };
        let header = Header {
            merkle_root: MerkleRoot::from([0; 32]),
            prev_side_hash: None,
            prev_main_hash: main_block_hash,
            roots: Vec::new(),
        };
        let mut rwtxn = env.write_txn()?;
        archive.put_main_header_info(&mut rwtxn, &header_info)?;
        archive.put_header(&mut rwtxn, &header)?;
        state.tip.put(&mut rwtxn, &(), &header.hash())?;
        assert_eq!(
            state.main_header_infos.try_get(&rwtxn, &main_block_hash)?,
            Some(header_info)
        );
        assert_eq!(
            state.try_get_tip_prev_main_hash(&rwtxn)?,
            Some(main_block_hash)
        );
        Ok(())
    }
}
