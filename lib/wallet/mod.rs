use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use bitcoin::amount::CheckedSum as _;
use byteorder::{BigEndian, ByteOrder};
use fallible_iterator::FallibleIterator as _;
use futures::{Stream, StreamExt};
use heed::types::{Bytes, SerdeBincode, U8, Unit};
use sneed::{
    DbError, Env, EnvError, RwTxnError, UnitKey, db::error as db_error,
};
use thiserror::Error;
use tokio_stream::{StreamMap, wrappers::WatchStream};
use transitive::Transitive;

use crate::{
    types::{
        Accumulator, Address, AmountOverflowError, AmountUnderflowError,
        AuthorizedTransaction, CoinbaseTxid, GetValue, InPoint, OutPoint,
        OutPointKey, Output, OutputContent, ParentChainType, PointedOutput,
        SpentOutput, SwapId, Transaction, TxData, UtreexoError,
        UtreexoNodeHash, VERSION, Version,
        authorization::{
            Authorization, SigningKey, get_address, rand_core::CryptoRng,
        },
        hash,
        transaction::outpoint::{COINBASE_MATURITY, DEPOSIT_MATURITY},
        wallet::Balance,
    },
    util::Watchable,
};

pub use crate::types::bip32;

#[allow(clippy::duplicated_attributes)]
#[derive(Debug, Error, Transitive)]
#[transitive(
    from(db_error::Delete, DbError),
    from(db_error::Get, DbError),
    from(db_error::Put, DbError)
)]
pub enum Error {
    #[error("address {address} does not exist")]
    AddressDoesNotExist { address: crate::types::Address },
    #[error(transparent)]
    AmountOverflow(#[from] AmountOverflowError),
    #[error(transparent)]
    AmountUnderflow(#[from] AmountUnderflowError),
    #[error("authorization error")]
    Authorization(#[from] crate::types::error::Authorization),
    #[error("bip32 error")]
    Bip32(#[from] bip32::Error),
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("Database env error")]
    DbEnv(#[from] EnvError),
    #[error("Database write error")]
    DbWrite(#[from] RwTxnError),
    #[error(
        "Incompatible DB version ({}). Please clear the DB (`{}`) and re-sync",
        .version,
        .db_path.display()
    )]
    IncompatibleVersion { version: Version, db_path: PathBuf },
    #[error("io error")]
    Io(#[from] std::io::Error),
    #[error("no index for address {address}")]
    NoIndex { address: Address },
    #[error(
        "wallet does not have a seed (set with RPC `set-seed-from-mnemonic`)"
    )]
    NoSeed,
    #[error(
        "not enough funds: need {needed}, spendable {spendable} ({immature} still maturing)"
    )]
    NotEnoughFunds {
        needed: bitcoin::Amount,
        spendable: bitcoin::Amount,
        immature: bitcoin::Amount,
    },
    #[error("no transfer destination")]
    NoTransferDestination,
    #[error("utxo does not exist")]
    NoUtxo,
    #[error("failed to parse mnemonic seed phrase")]
    ParseMnemonic(#[source] bip39::ErrorKind),
    #[error("seed has already been set")]
    SeedAlreadyExists,
    #[error(transparent)]
    Utreexo(#[from] UtreexoError),
}

/// Number of addresses that the wallet watches past the last issued address.
/// A wallet restored from a seed finds coins on these addresses.
pub const ADDRESS_LOOKAHEAD: u32 = 20;

/// Marker type for Wallet Env
pub struct WalletEnv;

type DatabaseUnique<KC, DC> = sneed::DatabaseUnique<KC, DC, WalletEnv>;
type RoTxn<'a> = sneed::RoTxn<'a, heed::AnyTls, WalletEnv>;
type RwTxn<'a> = sneed::RwTxn<'a, WalletEnv>;

/// The coins a wallet picked for a transaction.
pub struct SelectedCoins {
    pub total: bitcoin::Amount,
    pub coins: HashMap<OutPoint, Output>,
    /// The picked coins that no block carries yet. The accumulator holds no
    /// leaf for them, so a proof leaves them out.
    pub unconfirmed: HashSet<OutPoint>,
}

#[derive(Clone)]
pub struct Wallet {
    env: sneed::Env<heed::WithoutTls, WalletEnv>,
    // Seed is always [u8; 64], but due to serde not implementing serialize
    // for [T; 64], use heed's `Bytes`
    // TODO: Don't store the seed in plaintext.
    seed: DatabaseUnique<U8, Bytes>,
    /// Map each address to it's index
    address_to_index:
        DatabaseUnique<SerdeBincode<Address>, SerdeBincode<[u8; 4]>>,
    /// Sidechain heights for each coinbase txid
    coinbase_height:
        DatabaseUnique<SerdeBincode<CoinbaseTxid>, SerdeBincode<u32>>,
    /// Mainchain heights for each deposit txid
    deposit_mainchain_height:
        DatabaseUnique<SerdeBincode<bitcoin::Txid>, SerdeBincode<u32>>,
    /// Map each address index to an address. Holds the issued addresses and
    /// the `ADDRESS_LOOKAHEAD` addresses after them.
    index_to_address:
        DatabaseUnique<SerdeBincode<[u8; 4]>, SerdeBincode<Address>>,
    /// Index of the last address that the wallet issued or that received an
    /// output. 0 if there is no such address, because issued indexes start
    /// at 1.
    last_issued_index: DatabaseUnique<UnitKey, SerdeBincode<u32>>,
    utxos: DatabaseUnique<OutPointKey, SerdeBincode<Output>>,
    stxos: DatabaseUnique<OutPointKey, SerdeBincode<SpentOutput>>,
    /// Unconfirmed outputs that the wallet may spend. The node fills it from
    /// the mempool on every sync.
    unconfirmed_utxos: DatabaseUnique<OutPointKey, SerdeBincode<Output>>,
    /// Confirmed outputs that a mempool transaction already spends. Picking
    /// one again would make a double spend that the mempool refuses.
    mempool_spent_utxos: DatabaseUnique<OutPointKey, Unit>,
    _version: DatabaseUnique<UnitKey, SerdeBincode<Version>>,
}

impl Wallet {
    pub const NUM_DBS: u32 = 11;

    pub fn new(path: &Path) -> Result<Self, Error> {
        std::fs::create_dir_all(path)?;
        // Wallet data includes the BIP39 seed in plaintext today. Restrict the
        // directory so only the node user can read it (best-effort on Unix).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(path, perms)?;
        }
        let env = {
            use heed::EnvFlags;
            let mut env_open_options =
                heed::EnvOpenOptions::new().read_txn_without_tls();
            env_open_options
                .map_size(10 * 1024 * 1024) // 10MB
                .max_dbs(Self::NUM_DBS);
            // Wallet durability flags:
            // - WRITE_MAP reduces copy overhead for writes.
            // - NO_READ_AHEAD improves random access on SSDs.
            //
            // Unlike the node state DB, we deliberately do NOT set NO_SYNC /
            // NO_META_SYNC / MAP_ASYNC here. The wallet stores the BIP39 seed
            // and spendable UTXO metadata that cannot be reconstructed from
            // the public chain alone after a crash; fsync on commit is the
            // correct durability trade-off.
            //
            // TODO: Don't store the seed in plaintext (encrypt at rest).
            #[cfg(not(windows))]
            let durable_flags = EnvFlags::WRITE_MAP | EnvFlags::NO_READ_AHEAD;
            // With WRITE_MAP, LMDB opens no sync handle for the meta page, but
            // a Windows commit without NO_SYNC writes the meta page to it.
            #[cfg(windows)]
            let durable_flags = EnvFlags::empty();
            unsafe { env_open_options.flags(durable_flags) };
            unsafe { Env::open(&env_open_options, path) }
                .map_err(EnvError::from)?
        };
        let mut rwtxn = env.write_txn().map_err(EnvError::from)?;
        let seed_db = DatabaseUnique::create(&env, &mut rwtxn, "seed")
            .map_err(EnvError::from)?;
        let address_to_index =
            DatabaseUnique::create(&env, &mut rwtxn, "address_to_index")
                .map_err(EnvError::from)?;
        let coinbase_height =
            DatabaseUnique::create(&env, &mut rwtxn, "coinbase_height")
                .map_err(EnvError::from)?;
        let deposit_mainchain_height = DatabaseUnique::create(
            &env,
            &mut rwtxn,
            "deposit_mainchain_height",
        )
        .map_err(EnvError::from)?;
        let index_to_address =
            DatabaseUnique::create(&env, &mut rwtxn, "index_to_address")
                .map_err(EnvError::from)?;
        let last_issued_index =
            DatabaseUnique::create(&env, &mut rwtxn, "last_issued_index")
                .map_err(EnvError::from)?;
        let utxos = DatabaseUnique::create(&env, &mut rwtxn, "utxos")
            .map_err(EnvError::from)?;
        let stxos = DatabaseUnique::create(&env, &mut rwtxn, "stxos")
            .map_err(EnvError::from)?;
        let unconfirmed_utxos =
            DatabaseUnique::create(&env, &mut rwtxn, "unconfirmed_utxos")
                .map_err(EnvError::from)?;
        let mempool_spent_utxos =
            DatabaseUnique::create(&env, &mut rwtxn, "mempool_spent_utxos")
                .map_err(EnvError::from)?;
        let version = DatabaseUnique::create(&env, &mut rwtxn, "version")
            .map_err(EnvError::from)?;
        match version.try_get(&rwtxn, &()).map_err(DbError::from)? {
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
            None => version
                .put(&mut rwtxn, &(), &*VERSION)
                .map_err(DbError::from)?,
        };
        let wallet = Self {
            env: env.clone(),
            seed: seed_db,
            address_to_index,
            coinbase_height,
            deposit_mainchain_height,
            index_to_address,
            last_issued_index,
            utxos,
            stxos,
            unconfirmed_utxos,
            mempool_spent_utxos,
            _version: version,
        };
        // A wallet from before the lookahead issued every address it holds.
        if wallet
            .last_issued_index
            .try_get(&rwtxn, &())
            .map_err(DbError::from)?
            .is_none()
        {
            let last_index = wallet.last_derived_index(&rwtxn)?;
            wallet
                .last_issued_index
                .put(&mut rwtxn, &(), &last_index)
                .map_err(DbError::from)?;
        }
        if wallet
            .seed
            .try_get(&rwtxn, &0)
            .map_err(DbError::from)?
            .is_some()
        {
            wallet.derive_lookahead(&mut rwtxn)?;
        }
        rwtxn.commit().map_err(RwTxnError::from)?;
        Ok(wallet)
    }

    /// Overwrite the seed, or set it if it does not already exist.
    pub fn overwrite_seed(&self, seed: &[u8; 64]) -> Result<(), Error> {
        let mut rwtxn = self.env.write_txn().map_err(EnvError::from)?;
        self.seed.put(&mut rwtxn, &0, seed).map_err(DbError::from)?;
        self.address_to_index
            .clear(&mut rwtxn)
            .map_err(DbError::from)?;
        self.index_to_address
            .clear(&mut rwtxn)
            .map_err(DbError::from)?;
        self.last_issued_index
            .put(&mut rwtxn, &(), &0)
            .map_err(DbError::from)?;
        self.utxos.clear(&mut rwtxn).map_err(DbError::from)?;
        self.stxos.clear(&mut rwtxn).map_err(DbError::from)?;
        self.unconfirmed_utxos
            .clear(&mut rwtxn)
            .map_err(DbError::from)?;
        self.mempool_spent_utxos
            .clear(&mut rwtxn)
            .map_err(DbError::from)?;
        self.derive_lookahead(&mut rwtxn)?;
        rwtxn.commit().map_err(RwTxnError::from)?;
        Ok(())
    }

    pub fn has_seed(&self) -> Result<bool, Error> {
        let rotxn = self.env.read_txn().map_err(EnvError::from)?;
        Ok(self
            .seed
            .try_get(&rotxn, &0)
            .map_err(DbError::from)?
            .is_some())
    }

    /// Set the seed, if it does not already exist
    pub fn set_seed(&self, seed: &[u8; 64]) -> Result<(), Error> {
        let rotxn = self.env.read_txn().map_err(EnvError::from)?;
        match self.seed.try_get(&rotxn, &0).map_err(DbError::from)? {
            Some(current_seed) => {
                if current_seed == seed {
                    Ok(())
                } else {
                    Err(Error::SeedAlreadyExists)
                }
            }
            None => {
                drop(rotxn);
                self.overwrite_seed(seed)
            }
        }
    }

    /// Set the seed from a mnemonic seed phrase and a BIP39 passphrase,
    /// if the seed does not already exist. An empty passphrase is the same as
    /// no passphrase.
    pub fn set_seed_from_mnemonic(
        &self,
        mnemonic: &str,
        passphrase: &str,
    ) -> Result<(), Error> {
        let mnemonic =
            bip39::Mnemonic::from_phrase(mnemonic, bip39::Language::English)
                .map_err(Error::ParseMnemonic)?;
        let seed = bip39::Seed::new(&mnemonic, passphrase);
        let seed_bytes: [u8; 64] = seed.as_bytes().try_into().unwrap();
        self.set_seed(&seed_bytes)
    }

    /// `is_locked` returns true for an outpoint that is locked to a swap
    #[allow(clippy::too_many_arguments)]
    pub fn create_withdrawal<F>(
        &self,
        accumulator: &Accumulator,
        spend_height: u32,
        main_height: u32,
        spend_zero_conf_change: bool,
        main_address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
        value: bitcoin::Amount,
        main_fee: bitcoin::Amount,
        fee: bitcoin::Amount,
        is_locked: F,
    ) -> Result<Transaction, Error>
    where
        F: Fn(&OutPoint) -> bool,
    {
        tracing::trace!(
            accumulator = %accumulator.0,
            fee = %fee.display_dynamic(),
            ?main_address,
            main_fee = %main_fee.display_dynamic(),
            value = %value.display_dynamic(),
            "Creating withdrawal"
        );
        let selected = self.select_coins_with_filter(
            spend_height,
            main_height,
            value
                .checked_add(fee)
                .ok_or(AmountOverflowError)?
                .checked_add(main_fee)
                .ok_or(AmountOverflowError)?,
            spend_zero_conf_change,
            is_locked,
        )?;
        let change = selected.total - value - fee - main_fee;

        let inputs: Vec<_> = selected
            .coins
            .into_iter()
            .map(|(outpoint, output)| {
                let utxo_hash = hash(&PointedOutput { outpoint, output });
                (outpoint, utxo_hash)
            })
            .collect();
        let input_utxo_hashes: Vec<UtreexoNodeHash> = inputs
            .iter()
            .filter(|(outpoint, _)| !selected.unconfirmed.contains(outpoint))
            .map(|(_, hash)| hash.into())
            .collect();
        let proof = accumulator.prove(&input_utxo_hashes)?;
        let outputs = vec![
            Output {
                address: self.get_new_address()?,
                content: OutputContent::Withdrawal {
                    value,
                    main_fee,
                    main_address,
                },
            },
            Output {
                address: self.get_new_address()?,
                content: OutputContent::Value(change),
            },
        ]
        .into();
        Ok(Transaction {
            inputs: inputs.into(),
            proof,
            outputs,
            data: TxData::Regular,
        })
    }

    /// `is_locked` returns true for an outpoint that is locked to a swap
    #[allow(clippy::too_many_arguments)]
    pub fn create_transaction<F>(
        &self,
        accumulator: &Accumulator,
        spend_height: u32,
        main_height: u32,
        spend_zero_conf_change: bool,
        address: Address,
        value: bitcoin::Amount,
        fee: bitcoin::Amount,
        is_locked: F,
    ) -> Result<Transaction, Error>
    where
        F: Fn(&OutPoint) -> bool,
    {
        self.create_transaction_many(
            spend_height,
            main_height,
            spend_zero_conf_change,
            accumulator,
            &BTreeMap::from([(address, value)]),
            fee,
            is_locked,
        )
    }

    /// Pay each address in `dests`, and pay the change to a new address.
    /// `is_locked` returns true for an outpoint that is locked to a swap.
    #[allow(clippy::too_many_arguments)]
    pub fn create_transaction_many<F>(
        &self,
        spend_height: u32,
        main_height: u32,
        spend_zero_conf_change: bool,
        accumulator: &Accumulator,
        dests: &BTreeMap<Address, bitcoin::Amount>,
        fee: bitcoin::Amount,
        is_locked: F,
    ) -> Result<Transaction, Error>
    where
        F: Fn(&OutPoint) -> bool,
    {
        if dests.is_empty() {
            return Err(Error::NoTransferDestination);
        }
        let value = dests
            .values()
            .try_fold(bitcoin::Amount::ZERO, |total, value| {
                total.checked_add(*value)
            })
            .ok_or(AmountOverflowError)?;
        let selected = self.select_coins_with_filter(
            spend_height,
            main_height,
            value.checked_add(fee).ok_or(AmountOverflowError)?,
            spend_zero_conf_change,
            is_locked,
        )?;
        let change = selected.total - value - fee;
        let inputs: Vec<_> = selected
            .coins
            .into_iter()
            .map(|(outpoint, output)| {
                let utxo_hash = hash(&PointedOutput { outpoint, output });
                (outpoint, utxo_hash)
            })
            .collect();
        let input_utxo_hashes: Vec<UtreexoNodeHash> = inputs
            .iter()
            .filter(|(outpoint, _)| !selected.unconfirmed.contains(outpoint))
            .map(|(_, hash)| hash.into())
            .collect();
        let proof = accumulator.prove(&input_utxo_hashes)?;
        let mut outputs: Vec<Output> = dests
            .iter()
            .map(|(address, value)| Output {
                address: *address,
                content: OutputContent::Value(*value),
            })
            .collect();
        outputs.push(Output {
            address: self.get_new_address()?,
            content: OutputContent::Value(change),
        });
        Ok(Transaction {
            inputs: inputs.into(),
            proof,
            outputs: outputs.into(),
            data: TxData::Regular,
        })
    }

    /// Create a SwapCreate transaction for L2 → L1 swaps
    /// If l2_recipient is None, creates an open swap (anyone can fill it)
    /// `is_locked` is an optional function that returns true if an outpoint is locked to a swap
    #[allow(clippy::too_many_arguments)]
    pub fn create_swap_create_tx<F>(
        &self,
        accumulator: &Accumulator,
        spend_height: u32,
        main_height: u32,
        parent_chain: ParentChainType,
        l1_recipient_address: String,
        l1_amount: bitcoin::Amount,
        l2_recipient: Option<Address>, // Optional - None = open swap
        l2_amount: bitcoin::Amount,
        required_confirmations: Option<u32>,
        fee: bitcoin::Amount,
        is_locked: F,
    ) -> Result<(Transaction, SwapId), Error>
    where
        F: Fn(&OutPoint) -> bool,
    {
        tracing::trace!(
            ?parent_chain,
            ?l1_recipient_address,
            l1_amount = %l1_amount.display_dynamic(),
            ?l2_recipient,
            l2_amount = %l2_amount.display_dynamic(),
            fee = %fee.display_dynamic(),
            "Creating swap create transaction"
        );

        // 1. Select UTXOs first (we need the sender address from the UTXOs)
        // IMPORTANT: We must use the address from the first UTXO being spent, not a new address.
        // The validation logic in lib/state/swap.rs uses the address from the first input's UTXO
        // to compute the swap ID, so we must match that here.
        let required_total =
            l2_amount.checked_add(fee).ok_or(AmountOverflowError)?;
        // The escrow funds come from confirmed coins only.
        let SelectedCoins {
            total,
            coins,
            unconfirmed: _,
        } = self.select_coins_with_filter(
            spend_height,
            main_height,
            required_total,
            false,
            is_locked,
        )?;
        let change = total - l2_amount - fee;

        // Get the sender address from the first UTXO (this is what validation will use)
        // This should never be None since select_coins would have failed if there were no coins
        let l2_sender_address = coins
            .values()
            .next()
            .expect("select_coins returned empty HashMap - this should never happen")
            .address;

        // Compute swap ID using the address from the first UTXO
        // This must match what validation computes in lib/state/swap.rs
        let swap_id = SwapId::from_l2_to_l1(
            &l1_recipient_address,
            l1_amount,
            &l2_sender_address,
            l2_recipient.as_ref(), // Optional
        );

        tracing::debug!(
            swap_id = %swap_id,
            l2_sender_address = %l2_sender_address,
            "Computed swap ID using sender address from first UTXO"
        );

        // 3. Create inputs
        let inputs: Vec<_> = coins
            .into_iter()
            .map(|(outpoint, output)| {
                let utxo_hash = hash(&PointedOutput { outpoint, output });
                (outpoint, utxo_hash)
            })
            .collect();
        let input_utxo_hashes: Vec<UtreexoNodeHash> =
            inputs.iter().map(|(_, hash)| hash.into()).collect();
        let proof = accumulator.prove(&input_utxo_hashes)?;

        // 4. Create outputs with SwapPending content
        // For pre-specified swaps, the output is owned by the recipient who
        // will claim it, so they can sign the SwapClaim transaction.
        // For open swaps (l2_recipient is None), we use the creator's address
        // since the recipient is unknown at creation time.
        let swap_output_address = l2_recipient.unwrap_or(l2_sender_address);
        let outputs: Vec<Output> = vec![
            Output {
                address: swap_output_address,
                content: OutputContent::SwapPending {
                    value: l2_amount,
                    swap_id: swap_id.0,
                },
            },
            Output {
                address: self.get_new_address()?,
                content: OutputContent::Value(change),
            },
        ];

        // 5. Create transaction with SwapCreate data
        let required_confirmations = required_confirmations
            .unwrap_or_else(|| parent_chain.default_confirmations());
        let tx = Transaction {
            inputs: inputs.into(),
            proof,
            outputs: outputs.into(),
            data: TxData::SwapCreate {
                swap_id: swap_id.0,
                parent_chain,
                l1_txid_bytes: vec![0u8; 32], // Placeholder for L2 → L1
                required_confirmations,
                l2_recipient, // Optional
                l2_amount: l2_amount.to_sat(),
                l1_recipient_address,
                l1_amount: l1_amount.to_sat(),
            },
        };

        Ok((tx, swap_id))
    }

    /// Create a SwapClaim transaction
    /// For pre-specified swaps: recipient should be swap.l2_recipient
    /// For open swaps: recipient should be the claimer's L2 address (l2_claimer_address)
    pub fn create_swap_claim_tx(
        &self,
        accumulator: &Accumulator,
        swap_id: SwapId,
        recipient: Address,
        locked_outputs: Vec<(OutPoint, Output)>,
        l2_claimer_address: Option<Address>, // Required for open swaps
        l1_proof: Vec<u8>,
    ) -> Result<Transaction, Error> {
        tracing::trace!(
            swap_id = %swap_id,
            ?recipient,
            num_outputs = locked_outputs.len(),
            "Creating swap claim transaction"
        );

        // 1. Create inputs from locked outputs
        let inputs: Vec<_> = locked_outputs
            .iter()
            .map(|(outpoint, output)| {
                let utxo_hash = hash(&PointedOutput {
                    outpoint: *outpoint,
                    output: output.clone(),
                });
                (*outpoint, utxo_hash)
            })
            .collect();

        let input_utxo_hashes: Vec<UtreexoNodeHash> =
            inputs.iter().map(|(_, hash)| hash.into()).collect();
        let proof = accumulator.prove(&input_utxo_hashes)?;

        // 2. Calculate total value from locked outputs
        let mut total_value = bitcoin::Amount::ZERO;
        for (_, output) in &locked_outputs {
            total_value = total_value
                .checked_add(output.get_value())
                .ok_or(AmountOverflowError)?;
        }

        // 3. Create output to swap recipient
        let outputs: Vec<Output> = vec![Output {
            address: recipient,
            content: OutputContent::Value(total_value),
        }];

        // 4. Create transaction with SwapClaim data
        let tx = Transaction {
            inputs: inputs.into(),
            proof,
            outputs: outputs.into(),
            data: TxData::SwapClaim {
                swap_id: swap_id.0,
                l2_claimer_address, // For open swaps
                proof_data: Some(l1_proof),
            },
        };

        Ok(tx)
    }

    /// Create a `SwapCancel` transaction that spends `locked_outputs`, each
    /// output locked to the swap, and pays them back to a new address, less
    /// `fee`.
    pub fn create_swap_cancel_tx(
        &self,
        accumulator: &Accumulator,
        swap_id: SwapId,
        locked_outputs: Vec<(OutPoint, Output)>,
        fee: bitcoin::Amount,
    ) -> Result<Transaction, Error> {
        let total_value = locked_outputs
            .iter()
            .map(|(_, output)| output.get_value())
            .checked_sum()
            .ok_or(AmountOverflowError)?;
        let value = total_value.checked_sub(fee).ok_or(AmountUnderflowError)?;
        let inputs: Vec<_> = locked_outputs
            .into_iter()
            .map(|(outpoint, output)| {
                let utxo_hash = hash(&PointedOutput { outpoint, output });
                (outpoint, utxo_hash)
            })
            .collect();
        let input_utxo_hashes: Vec<UtreexoNodeHash> =
            inputs.iter().map(|(_, hash)| hash.into()).collect();
        let proof = accumulator.prove(&input_utxo_hashes)?;
        Ok(Transaction {
            inputs: inputs.into(),
            proof,
            outputs: vec![Output {
                address: self.get_new_address()?,
                content: OutputContent::Value(value),
            }]
            .into(),
            data: TxData::SwapCancel { swap_id: swap_id.0 },
        })
    }

    /// Create a `SwapAccept` transaction reserving an open swap for a claimer.
    ///
    /// Consensus accepts the reservation only if the transaction spends an
    /// input owned by the address it reserves for — that is how a node proves
    /// the reserver controls it — so coin selection is restricted to that
    /// address. Passing `None` reserves for the address of whichever coin is
    /// selected, which is the common case: the caller just wants the swap held
    /// for a wallet they own.
    ///
    /// `is_locked` returns true for outpoints locked to a swap.
    pub fn create_swap_accept_tx<F>(
        &self,
        accumulator: &Accumulator,
        swap_id: SwapId,
        l2_claimer_address: Option<Address>,
        fee: bitcoin::Amount,
        is_locked: F,
    ) -> Result<Transaction, Error>
    where
        F: Fn(&OutPoint) -> bool,
    {
        let mempool_spent = self.get_mempool_spent_utxos()?;
        let mut candidates: Vec<(OutPoint, Output)> = self
            .get_utxos()?
            .into_iter()
            .filter(|(outpoint, output)| {
                !mempool_spent.contains(outpoint)
                    && !output.content.is_withdrawal()
                    && !output.content.is_swap_pending()
                    && !is_locked(outpoint)
                    && l2_claimer_address
                        .is_none_or(|addr| output.address == addr)
                    && output.get_value() >= fee
            })
            .collect();
        // Spend the smallest coin that covers the fee, to leave larger coins
        // available for the L1-side payment this reservation commits to.
        candidates.sort_by_key(|(_, output)| output.get_value());
        let (outpoint, output) =
            candidates.into_iter().next().ok_or(Error::NotEnoughFunds {
                needed: fee,
                spendable: bitcoin::Amount::ZERO,
                immature: bitcoin::Amount::ZERO,
            })?;

        let claimer = l2_claimer_address.unwrap_or(output.address);
        let value = output.get_value();
        let change = value.checked_sub(fee).ok_or(AmountUnderflowError)?;

        let utxo_hash = hash(&PointedOutput {
            outpoint,
            output: output.clone(),
        });
        let proof = accumulator.prove(&[utxo_hash.into()])?;

        let mut outputs: Vec<Output> = Vec::new();
        if change > bitcoin::Amount::ZERO {
            outputs.push(Output {
                address: self.get_new_address()?,
                content: OutputContent::Value(change),
            });
        }

        Ok(Transaction {
            inputs: vec![(outpoint, utxo_hash)].into(),
            proof,
            outputs: outputs.into(),
            data: TxData::SwapAccept {
                swap_id: swap_id.0,
                l2_claimer_address: claimer,
            },
        })
    }

    /// Pick coins worth at least `value`, which will be spendable after the
    /// sidechain height and prev_main_height are greater than or equal to the
    /// specified heights. A confirmed coin comes first, so a chain of
    /// unconfirmed transactions only forms when the confirmed coins fall
    /// short. Bitcoin Core orders its coin selection the same way.
    ///
    /// `spend_zero_conf_change` decides whether the wallet's own unconfirmed
    /// change joins the pick at all.
    pub fn select_coins(
        &self,
        spend_height: u32,
        main_height: u32,
        value: bitcoin::Amount,
        spend_zero_conf_change: bool,
    ) -> Result<SelectedCoins, Error> {
        self.select_coins_with_filter(
            spend_height,
            main_height,
            value,
            spend_zero_conf_change,
            |_| false,
        )
    }

    /// As [`Self::select_coins`], but skip each outpoint for which
    /// `is_locked` returns true. A locked `SwapPending` output is spendable
    /// only in a `SwapClaim`.
    pub fn select_coins_with_filter<F>(
        &self,
        spend_height: u32,
        main_height: u32,
        value: bitcoin::Amount,
        spend_zero_conf_change: bool,
        is_locked: F,
    ) -> Result<SelectedCoins, Error>
    where
        F: Fn(&OutPoint) -> bool,
    {
        use rayon::prelude::ParallelSliceMut;
        let rotxn = self.env.read_txn().map_err(EnvError::from)?;
        let mempool_spent: HashSet<OutPointKey> = self
            .mempool_spent_utxos
            .iter_keys(&rotxn)
            .map_err(DbError::from)?
            .collect()
            .map_err(DbError::from)?;
        let mut utxos: Vec<_> = self
            .utxos
            .iter(&rotxn)
            .map_err(DbError::from)?
            .collect::<Vec<_>>()
            .map_err(DbError::from)?;
        utxos.retain(|(outpoint_key, _)| !mempool_spent.contains(outpoint_key));
        utxos.par_sort_unstable_by_key(|(_, output)| output.get_value());
        let mut unconfirmed_utxos: Vec<_> = if spend_zero_conf_change {
            self.unconfirmed_utxos
                .iter(&rotxn)
                .map_err(DbError::from)?
                .collect()
                .map_err(DbError::from)?
        } else {
            Vec::new()
        };
        // An unconfirmed escrow output is not locked yet, and consensus
        // refuses a block that spends the escrow it makes.
        unconfirmed_utxos
            .retain(|(_, output)| !output.content.is_swap_pending());
        unconfirmed_utxos
            .par_sort_unstable_by_key(|(_, output)| output.get_value());
        let confirmed_count = utxos.len();

        let mut selected = HashMap::new();
        let mut unconfirmed = HashSet::new();
        let mut total = bitcoin::Amount::ZERO;
        let mut immature = bitcoin::Amount::ZERO;
        for (index, (outpoint_key, output)) in
            utxos.iter().chain(&unconfirmed_utxos).enumerate()
        {
            let outpoint: OutPoint = outpoint_key.into();
            if output.content.is_withdrawal() || is_locked(&outpoint) {
                continue;
            }
            if !self.is_mature(&rotxn, &outpoint, spend_height, main_height)? {
                immature = immature
                    .checked_add(output.get_value())
                    .ok_or(AmountOverflowError)?;
                continue;
            }
            if total > value {
                break;
            }
            total = total
                .checked_add(output.get_value())
                .ok_or(AmountOverflowError)?;
            selected.insert(outpoint, output.clone());
            if index >= confirmed_count {
                unconfirmed.insert(outpoint);
            }
        }
        if total < value {
            return Err(Error::NotEnoughFunds {
                needed: value,
                spendable: total,
                immature,
            });
        }
        Ok(SelectedCoins {
            total,
            coins: selected,
            unconfirmed,
        })
    }

    /// Whether `outpoint` is spendable at the given sidechain and mainchain
    /// heights, matching consensus maturity rules. An output with no recorded
    /// height counts as immature, so it shows as pending instead of failing
    /// the balance.
    fn is_mature(
        &self,
        rotxn: &RoTxn,
        outpoint: &OutPoint,
        spend_height: u32,
        main_height: u32,
    ) -> Result<bool, Error> {
        let (height, created_height, maturity) = match outpoint {
            OutPoint::Coinbase { txid, vout: _ } => (
                spend_height,
                self.coinbase_height
                    .try_get(rotxn, txid)
                    .map_err(DbError::from)?,
                COINBASE_MATURITY,
            ),
            OutPoint::Deposit(bitcoin::OutPoint { txid, vout: _ }) => (
                main_height,
                self.deposit_mainchain_height
                    .try_get(rotxn, txid)
                    .map_err(DbError::from)?,
                DEPOSIT_MATURITY,
            ),
            OutPoint::Regular { .. }
            | OutPoint::UnsuccessfulWithdrawal { .. } => return Ok(true),
        };
        Ok(created_height.is_some_and(|created_height| {
            height
                .checked_sub(created_height)
                .is_some_and(|height_diff| height_diff >= maturity)
        }))
    }

    pub fn delete_utxos(&self, outpoints: &[OutPoint]) -> Result<(), Error> {
        let mut rwtxn = self.env.write_txn().map_err(EnvError::from)?;
        for outpoint in outpoints {
            let key = OutPointKey::from(outpoint);
            if !self.utxos.delete(&mut rwtxn, &key)? {
                continue;
            };
            match outpoint {
                OutPoint::Coinbase { txid, vout: _ } => {
                    self.coinbase_height.delete(&mut rwtxn, txid)?;
                }
                OutPoint::Deposit(bitcoin::OutPoint { txid, vout: _ }) => {
                    self.deposit_mainchain_height.delete(&mut rwtxn, txid)?;
                }
                OutPoint::Regular { .. }
                | OutPoint::UnsuccessfulWithdrawal { .. } => (),
            }
        }
        rwtxn.commit().map_err(RwTxnError::from)?;
        Ok(())
    }

    pub fn spend_utxos(
        &self,
        spent: &[(OutPoint, InPoint)],
    ) -> Result<(), Error> {
        let mut txn = self.env.write_txn().map_err(EnvError::from)?;
        for (outpoint, inpoint) in spent {
            let key = OutPointKey::from(outpoint);
            let output =
                self.utxos.try_get(&txn, &key).map_err(DbError::from)?;
            if let Some(output) = output {
                self.utxos.delete(&mut txn, &key).map_err(DbError::from)?;
                let spent_output = SpentOutput {
                    output,
                    inpoint: *inpoint,
                };
                self.stxos
                    .put(&mut txn, &key, &spent_output)
                    .map_err(DbError::from)?;
            }
        }
        txn.commit().map_err(RwTxnError::from)?;
        Ok(())
    }

    /// Store the utxos. An output to an address in the lookahead marks that
    /// address and each address before it as issued, and moves the lookahead
    /// forward. Returns true if the wallet derived new addresses, which the
    /// caller must then scan.
    pub fn put_utxos(
        &self,
        coinbase_heights: &HashMap<CoinbaseTxid, u32>,
        deposit_main_heights: &HashMap<bitcoin::Txid, u32>,
        utxos: &HashMap<OutPoint, Output>,
    ) -> Result<bool, Error> {
        let mut rwtxn = self.env.write_txn().map_err(EnvError::from)?;
        let derived_new = self.put_utxos_txn(
            &mut rwtxn,
            coinbase_heights,
            deposit_main_heights,
            utxos,
        )?;
        rwtxn.commit().map_err(RwTxnError::from)?;
        Ok(derived_new)
    }

    /// Make the confirmed table say what the chain says. `utxos` is every
    /// output the chain holds for this wallet, and `spent` is what a block
    /// spent since the last call. Returns true as [`Self::put_utxos`] does.
    ///
    /// A block that disconnects takes an output off the chain without a spend,
    /// and it takes the utreexo leaf with it. A row that stays behind reads as
    /// confirmed, so `create_transaction` makes it a proof target and every
    /// send fails. Delete such a row here, where the chain's answer is known.
    pub fn sync_confirmed(
        &self,
        coinbase_heights: &HashMap<CoinbaseTxid, u32>,
        deposit_main_heights: &HashMap<bitcoin::Txid, u32>,
        utxos: &HashMap<OutPoint, Output>,
        spent: &[(OutPoint, InPoint)],
    ) -> Result<bool, Error> {
        let mut rwtxn = self.env.write_txn().map_err(EnvError::from)?;
        let derived_new = self.put_utxos_txn(
            &mut rwtxn,
            coinbase_heights,
            deposit_main_heights,
            utxos,
        )?;
        for (outpoint, inpoint) in spent {
            let key = OutPointKey::from(outpoint);
            let Some(output) =
                self.utxos.try_get(&rwtxn, &key).map_err(DbError::from)?
            else {
                continue;
            };
            self.utxos.delete(&mut rwtxn, &key).map_err(DbError::from)?;
            let spent_output = SpentOutput {
                output,
                inpoint: *inpoint,
            };
            self.stxos
                .put(&mut rwtxn, &key, &spent_output)
                .map_err(DbError::from)?;
        }
        let stale: Vec<OutPointKey> = self
            .utxos
            .iter_keys(&rwtxn)
            .map_err(DbError::from)?
            .filter(|key| Ok(!utxos.contains_key(&key.into())))
            .collect()
            .map_err(DbError::from)?;
        for key in &stale {
            self.utxos.delete(&mut rwtxn, key).map_err(DbError::from)?;
        }
        rwtxn.commit().map_err(RwTxnError::from)?;
        Ok(derived_new)
    }

    fn put_utxos_txn(
        &self,
        rwtxn: &mut RwTxn,
        coinbase_heights: &HashMap<CoinbaseTxid, u32>,
        deposit_main_heights: &HashMap<bitcoin::Txid, u32>,
        utxos: &HashMap<OutPoint, Output>,
    ) -> Result<bool, Error> {
        for (coinbase_txid, height) in coinbase_heights {
            self.coinbase_height.put(rwtxn, coinbase_txid, height)?;
        }
        for (deposit_txid, height) in deposit_main_heights {
            self.deposit_mainchain_height
                .put(rwtxn, deposit_txid, height)?;
        }
        let mut last_used_index = 0;
        for (outpoint, output) in utxos {
            let key = OutPointKey::from(outpoint);
            self.utxos.put(rwtxn, &key, output).map_err(DbError::from)?;
            // A new seed between the scan and this write clears the index.
            if let Some(index) = self
                .address_to_index
                .try_get(rwtxn, &output.address)
                .map_err(DbError::from)?
            {
                last_used_index =
                    last_used_index.max(BigEndian::read_u32(&index));
            }
        }
        let derived_new = if last_used_index
            > self
                .last_issued_index
                .get(rwtxn, &())
                .map_err(DbError::from)?
        {
            self.last_issued_index
                .put(rwtxn, &(), &last_used_index)
                .map_err(DbError::from)?;
            self.derive_lookahead(rwtxn)?
        } else {
            false
        };
        Ok(derived_new)
    }

    /// `available` counts only outputs spendable at the given sidechain and
    /// mainchain heights (see [`Self::select_coins`]). A confirmed output that
    /// a mempool transaction already spends counts for nothing, because the
    /// money left.
    ///
    /// An unconfirmed output always counts toward `total` and `unconfirmed`,
    /// the way Bitcoin Core always reports such value. It counts toward
    /// `available` only when `spend_zero_conf_change` lets the wallet take it.
    pub fn get_balance(
        &self,
        spend_height: u32,
        main_height: u32,
        spend_zero_conf_change: bool,
    ) -> Result<Balance, Error> {
        let mut balance = Balance::default();
        let txn = self.env.read_txn().map_err(EnvError::from)?;
        let () = self
            .utxos
            .iter(&txn)
            .map_err(DbError::from)?
            .map_err(|err| DbError::from(err).into())
            .for_each(|(outpoint_key, utxo)| {
                if self
                    .mempool_spent_utxos
                    .try_get(&txn, &outpoint_key)
                    .map_err(DbError::from)?
                    .is_some()
                {
                    return Ok(());
                }
                let value = utxo.get_value();
                balance.total = balance
                    .total
                    .checked_add(value)
                    .ok_or(AmountOverflowError)?;
                if !utxo.content.is_withdrawal()
                    && self.is_mature(
                        &txn,
                        &outpoint_key.into(),
                        spend_height,
                        main_height,
                    )?
                {
                    balance.available = balance
                        .available
                        .checked_add(value)
                        .ok_or(AmountOverflowError)?;
                }
                Ok::<_, Error>(())
            })?;
        let () = self
            .unconfirmed_utxos
            .iter(&txn)
            .map_err(DbError::from)?
            .map_err(|err| DbError::from(err).into())
            .for_each(|(_, utxo)| {
                let value = utxo.get_value();
                balance.total = balance
                    .total
                    .checked_add(value)
                    .ok_or(AmountOverflowError)?;
                balance.unconfirmed = balance
                    .unconfirmed
                    .checked_add(value)
                    .ok_or(AmountOverflowError)?;
                if spend_zero_conf_change
                    && !utxo.content.is_withdrawal()
                    && !utxo.content.is_swap_pending()
                {
                    balance.available = balance
                        .available
                        .checked_add(value)
                        .ok_or(AmountOverflowError)?;
                }
                Ok::<_, Error>(())
            })?;
        Ok(balance)
    }

    /// Replace what the wallet knows about the mempool: the unconfirmed
    /// outputs it may spend, and the confirmed outputs a mempool transaction
    /// already spends. The node states both on every sync, so a wholesale
    /// replacement leaves no stale row behind when a transaction drops out.
    pub fn set_mempool_view(
        &self,
        unconfirmed: &HashMap<OutPoint, Output>,
        spent: &HashSet<OutPoint>,
    ) -> Result<(), Error> {
        let mut rwtxn = self.env.write_txn().map_err(EnvError::from)?;
        self.unconfirmed_utxos
            .clear(&mut rwtxn)
            .map_err(DbError::from)?;
        self.mempool_spent_utxos
            .clear(&mut rwtxn)
            .map_err(DbError::from)?;
        for (outpoint, output) in unconfirmed {
            self.unconfirmed_utxos
                .put(&mut rwtxn, &OutPointKey::from(outpoint), output)
                .map_err(DbError::from)?;
        }
        for outpoint in spent {
            self.mempool_spent_utxos
                .put(&mut rwtxn, &OutPointKey::from(outpoint), &())
                .map_err(DbError::from)?;
        }
        rwtxn.commit().map_err(RwTxnError::from)?;
        Ok(())
    }

    pub fn get_mempool_spent_utxos(&self) -> Result<HashSet<OutPoint>, Error> {
        let rotxn = self.env.read_txn().map_err(EnvError::from)?;
        let outpoints: HashSet<OutPoint> = self
            .mempool_spent_utxos
            .iter_keys(&rotxn)
            .map_err(DbError::from)?
            .map(|key| Ok((&key).into()))
            .collect()
            .map_err(DbError::from)?;
        Ok(outpoints)
    }

    pub fn get_unconfirmed_utxos(
        &self,
    ) -> Result<HashMap<OutPoint, Output>, Error> {
        let rotxn = self.env.read_txn().map_err(EnvError::from)?;
        let utxos: HashMap<OutPoint, Output> = self
            .unconfirmed_utxos
            .iter(&rotxn)
            .map_err(DbError::from)?
            .map(|(key, output)| Ok((key.into(), output)))
            .collect()
            .map_err(DbError::from)?;
        Ok(utxos)
    }

    pub fn get_utxos(&self) -> Result<HashMap<OutPoint, Output>, Error> {
        let rotxn = self.env.read_txn().map_err(EnvError::from)?;
        let utxos: HashMap<OutPoint, Output> = self
            .utxos
            .iter(&rotxn)
            .map_err(DbError::from)?
            .map(|(key, output)| Ok((key.into(), output)))
            .collect()
            .map_err(DbError::from)?;
        Ok(utxos)
    }

    /// Get the issued addresses and the lookahead addresses.
    pub fn get_addresses(&self) -> Result<HashSet<Address>, Error> {
        let rotxn = self.env.read_txn().map_err(EnvError::from)?;
        let addresses: HashSet<_> = self
            .index_to_address
            .iter(&rotxn)
            .map_err(DbError::from)?
            .map(|(_, address)| Ok(address))
            .collect()
            .map_err(DbError::from)?;
        Ok(addresses)
    }

    pub fn authorize<R>(
        &self,
        mut rng: R,
        transaction: Transaction,
    ) -> Result<AuthorizedTransaction, Error>
    where
        R: CryptoRng,
    {
        let txn = self.env.read_txn().map_err(EnvError::from)?;
        let is_swap_claim =
            matches!(transaction.data, TxData::SwapClaim { .. });
        let mut authorizations = Vec::with_capacity(transaction.inputs.len());
        for (outpoint, _) in &transaction.inputs {
            let key = OutPointKey::from(outpoint);
            let spent_utxo =
                match self.utxos.try_get(&txn, &key).map_err(DbError::from)? {
                    Some(spent_utxo) => spent_utxo,
                    None => self
                        .unconfirmed_utxos
                        .try_get(&txn, &key)
                        .map_err(DbError::from)?
                        .ok_or(Error::NoUtxo)?,
                };
            let index = self
                .address_to_index
                .try_get(&txn, &spent_utxo.address)
                .map_err(DbError::from)?;
            // A SwapPending input of a SwapClaim belongs to the swap creator,
            // so the claimer signs it with its own key at index 0.
            let index = match index {
                Some(index) => BigEndian::read_u32(&index),
                None if is_swap_claim
                    && spent_utxo.content.is_swap_pending() =>
                {
                    0
                }
                None => {
                    return Err(Error::NoIndex {
                        address: spent_utxo.address,
                    });
                }
            };
            let signing_key = self.get_signing_key(&txn, index)?;
            let signature = crate::types::authorization::sign(
                &mut rng,
                &signing_key,
                &transaction,
            )?;
            authorizations.push(Authorization {
                verifying_key: signing_key.into(),
                signature,
            });
        }
        Ok(AuthorizedTransaction {
            authorizations,
            transaction,
        })
    }

    pub fn get_new_address(&self) -> Result<Address, Error> {
        let mut rwtxn = self.env.write_txn().map_err(EnvError::from)?;
        let index = self
            .last_issued_index
            .get(&rwtxn, &())
            .map_err(DbError::from)?
            + 1;
        self.last_issued_index
            .put(&mut rwtxn, &(), &index)
            .map_err(DbError::from)?;
        let _: bool = self.derive_lookahead(&mut rwtxn)?;
        let address = self
            .index_to_address
            .get(&rwtxn, &index.to_be_bytes())
            .map_err(DbError::from)?;
        rwtxn.commit().map_err(RwTxnError::from)?;
        Ok(address)
    }

    /// Gets the latest issued address.
    pub fn try_get_last_address(&self) -> Result<Option<Address>, Error> {
        let rotxn = self.env.read_txn().map_err(EnvError::from)?;
        let index = self
            .last_issued_index
            .get(&rotxn, &())
            .map_err(DbError::from)?;
        if index == 0 {
            return Ok(None);
        }
        let address = self
            .index_to_address
            .get(&rotxn, &index.to_be_bytes())
            .map_err(DbError::from)?;
        Ok(Some(address))
    }

    /// Gets the latest issued address, or issues a new one if no
    /// addresses have already been issued.
    pub fn get_or_generate_last_address(&self) -> Result<Address, Error> {
        if let Some(address) = self.try_get_last_address()? {
            Ok(address)
        } else {
            self.get_new_address()
        }
    }

    /// Get the number of issued addresses.
    pub fn get_num_addresses(&self) -> Result<u32, Error> {
        let rotxn = self.env.read_txn().map_err(EnvError::from)?;
        let index = self
            .last_issued_index
            .get(&rotxn, &())
            .map_err(DbError::from)?;
        Ok(index)
    }

    /// Get the issued addresses, without the lookahead.
    pub fn get_issued_addresses(&self) -> Result<Vec<Address>, Error> {
        let rotxn = self.env.read_txn().map_err(EnvError::from)?;
        let last_issued_index = self
            .last_issued_index
            .get(&rotxn, &())
            .map_err(DbError::from)?;
        let addresses = self
            .index_to_address
            .iter(&rotxn)
            .map_err(DbError::from)?
            .map(|(index, address)| Ok((BigEndian::read_u32(&index), address)))
            .take_while(|(index, _)| Ok(*index <= last_issued_index))
            .map(|(_, address)| Ok(address))
            .collect()
            .map_err(DbError::from)?;
        Ok(addresses)
    }

    /// Index of the last derived address, or 0 if there is none.
    fn last_derived_index(&self, rotxn: &RoTxn) -> Result<u32, Error> {
        let last_index = self
            .index_to_address
            .last(rotxn)
            .map_err(DbError::from)?
            .map_or(0, |(index, _)| BigEndian::read_u32(&index));
        Ok(last_index)
    }

    /// Derive each address up to `ADDRESS_LOOKAHEAD` past the last issued
    /// address. Returns true if it derived a new address.
    fn derive_lookahead(&self, rwtxn: &mut RwTxn) -> Result<bool, Error> {
        let last_issued_index = self
            .last_issued_index
            .get(rwtxn, &())
            .map_err(DbError::from)?;
        let first_index = self.last_derived_index(rwtxn)? + 1;
        let last_index = last_issued_index + ADDRESS_LOOKAHEAD;
        for index in first_index..=last_index {
            let signing_key = self.get_signing_key(rwtxn, index)?;
            let address = get_address(signing_key.into());
            let index = index.to_be_bytes();
            self.index_to_address
                .put(rwtxn, &index, &address)
                .map_err(DbError::from)?;
            self.address_to_index
                .put(rwtxn, &address, &index)
                .map_err(DbError::from)?;
        }
        Ok(first_index <= last_index)
    }

    fn get_signing_key(
        &self,
        rotxn: &RoTxn,
        index: u32,
    ) -> Result<SigningKey, Error> {
        let seed = self
            .seed
            .try_get(rotxn, &0)
            .map_err(DbError::from)?
            .ok_or(Error::NoSeed)?;
        Ok(bip32::derive_signing_key(seed, index)?)
    }
}

impl Watchable<()> for Wallet {
    type WatchStream = std::pin::Pin<Box<dyn Stream<Item = ()> + Send>>;

    /// Get a signal that notifies whenever the wallet changes
    fn watch(&self) -> Self::WatchStream {
        let Self {
            env: _,
            seed,
            address_to_index,
            coinbase_height: _,
            deposit_mainchain_height: _,
            index_to_address,
            last_issued_index,
            utxos,
            stxos,
            unconfirmed_utxos,
            mempool_spent_utxos,
            _version: _,
        } = self;
        let watchables = [
            seed.watch().clone(),
            address_to_index.watch().clone(),
            index_to_address.watch().clone(),
            last_issued_index.watch().clone(),
            utxos.watch().clone(),
            stxos.watch().clone(),
            unconfirmed_utxos.watch().clone(),
            mempool_spent_utxos.watch().clone(),
        ];
        let streams = StreamMap::from_iter(
            watchables.into_iter().map(WatchStream::new).enumerate(),
        );
        let streams_len = streams.len();
        Box::pin(streams.ready_chunks(streams_len).map(|signals| {
            assert_ne!(signals.len(), 0);
            #[allow(clippy::unused_unit)]
            ()
        }))
    }
}

#[cfg(test)]
mod tests {
    use crate::types::Txid;

    use super::*;

    fn temp_wallet_dir(name: &str) -> anyhow::Result<PathBuf> {
        use std::sync::atomic::{AtomicU32, Ordering};
        // Tests run in parallel, and the clock can give two of them one value.
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        Ok(std::env::temp_dir()
            .join(format!("coinshift_test_{name}_{nanos}_{count}")))
    }

    /// Issue `count` addresses from a wallet with `seed`, and return them.
    fn issue_addresses(
        seed: &[u8; 64],
        count: u32,
    ) -> anyhow::Result<Vec<Address>> {
        let dir = temp_wallet_dir("issuer")?;
        let wallet = Wallet::new(&dir)?;
        wallet.set_seed(seed)?;
        let addresses = (0..count)
            .map(|_| wallet.get_new_address())
            .collect::<Result<_, _>>()?;
        drop(wallet);
        std::fs::remove_dir_all(&dir)?;
        Ok(addresses)
    }

    fn utxo_to(address: Address, vout: u32) -> HashMap<OutPoint, Output> {
        HashMap::from([(
            OutPoint::Regular {
                txid: Txid([7; 32]),
                vout,
            },
            Output {
                address,
                content: OutputContent::Value(bitcoin::Amount::from_sat(1000)),
            },
        )])
    }

    fn put_utxos(
        wallet: &Wallet,
        utxos: HashMap<OutPoint, Output>,
    ) -> Result<bool, Error> {
        wallet.put_utxos(&HashMap::new(), &HashMap::new(), &utxos)
    }

    #[test]
    fn restored_wallet_finds_coins_on_unissued_addresses() -> anyhow::Result<()>
    {
        let seed = [3u8; 64];
        let issued = issue_addresses(&seed, 2 * ADDRESS_LOOKAHEAD + 1)?;

        let dir = temp_wallet_dir("restore")?;
        let wallet = Wallet::new(&dir)?;
        wallet.set_seed(&seed)?;
        assert_eq!(wallet.get_num_addresses()?, 0);
        assert!(wallet.get_issued_addresses()?.is_empty());
        let watched = wallet.get_addresses()?;
        assert_eq!(watched.len(), ADDRESS_LOOKAHEAD as usize);

        // The last lookahead address receives coins.
        let first_coins = issued[ADDRESS_LOOKAHEAD as usize - 1];
        assert!(watched.contains(&first_coins));
        let farther = issued[2 * ADDRESS_LOOKAHEAD as usize - 1];
        assert!(!watched.contains(&farther));
        assert!(put_utxos(&wallet, utxo_to(first_coins, 0))?);
        assert_eq!(wallet.get_num_addresses()?, ADDRESS_LOOKAHEAD);
        assert_eq!(
            wallet.get_addresses()?.len(),
            2 * ADDRESS_LOOKAHEAD as usize
        );

        // The next scan finds coins on an address of the new lookahead.
        assert!(wallet.get_addresses()?.contains(&farther));
        assert!(put_utxos(&wallet, utxo_to(farther, 1))?);
        assert_eq!(wallet.get_num_addresses()?, 2 * ADDRESS_LOOKAHEAD);
        assert_eq!(wallet.get_balance(0, 0, false)?.total.to_sat(), 2000);

        // A scan that finds nothing new derives nothing.
        assert!(!put_utxos(&wallet, utxo_to(first_coins, 0))?);

        // The wallet does not issue an address that received coins again.
        assert_eq!(
            wallet.get_new_address()?,
            issued[2 * ADDRESS_LOOKAHEAD as usize]
        );
        assert_eq!(wallet.get_issued_addresses()?, issued);

        drop(wallet);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn open_counts_old_addresses_as_issued() -> anyhow::Result<()> {
        let seed = [5u8; 64];
        let issued = issue_addresses(&seed, 3)?;

        // Make the DB of a wallet from before the lookahead: three issued
        // addresses and no `last_issued_index`.
        let dir = temp_wallet_dir("old")?;
        {
            let wallet = Wallet::new(&dir)?;
            wallet.set_seed(&seed)?;
            let mut rwtxn = wallet.env.write_txn()?;
            wallet.index_to_address.clear(&mut rwtxn)?;
            wallet.address_to_index.clear(&mut rwtxn)?;
            for (index, address) in (1u32..).zip(&issued) {
                let index = index.to_be_bytes();
                wallet.index_to_address.put(&mut rwtxn, &index, address)?;
                wallet.address_to_index.put(&mut rwtxn, address, &index)?;
            }
            assert!(wallet.last_issued_index.delete(&mut rwtxn, &())?);
            rwtxn.commit()?;
        }

        let wallet = Wallet::new(&dir)?;
        assert_eq!(wallet.get_num_addresses()?, 3);
        assert_eq!(wallet.try_get_last_address()?, Some(issued[2]));
        assert_eq!(wallet.get_issued_addresses()?, issued);
        assert_eq!(
            wallet.get_addresses()?.len(),
            3 + ADDRESS_LOOKAHEAD as usize
        );

        drop(wallet);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn overwrite_seed_resets_issued_addresses() -> anyhow::Result<()> {
        let dir = temp_wallet_dir("overwrite")?;
        let wallet = Wallet::new(&dir)?;
        wallet.set_seed(&[1u8; 64])?;
        let _: Address = wallet.get_new_address()?;
        let new_seed = [2u8; 64];
        wallet.overwrite_seed(&new_seed)?;
        assert_eq!(wallet.get_num_addresses()?, 0);
        assert_eq!(wallet.try_get_last_address()?, None);
        assert_eq!(wallet.get_addresses()?.len(), ADDRESS_LOOKAHEAD as usize);
        assert_eq!(
            wallet.get_new_address()?,
            issue_addresses(&new_seed, 1)?[0]
        );

        drop(wallet);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn test_get_or_generate_last_address() -> anyhow::Result<()> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let test_dir =
            std::env::temp_dir().join(format!("coinshift_test_wallet_{nanos}"));

        // Ensure clean state
        if test_dir.exists() {
            let _unused = std::fs::remove_dir_all(&test_dir);
        }

        let wallet = Wallet::new(&test_dir)?;

        // Seed must be set before we can generate addresses
        assert!(!wallet.has_seed()?);
        let seed = [1u8; 64];
        wallet.set_seed(&seed)?;
        assert!(wallet.has_seed()?);

        // Get last address when none have been generated
        let last = wallet.try_get_last_address()?;
        assert!(last.is_none());

        // The first call should generate the first address.
        let addr1 = wallet.get_or_generate_last_address()?;

        let last = wallet.try_get_last_address()?;
        assert_eq!(last, Some(addr1));

        let addr2 = wallet.get_or_generate_last_address()?;
        assert_eq!(addr1, addr2);

        let addr3 = wallet.get_new_address()?;
        assert_ne!(addr1, addr3);

        let last = wallet.try_get_last_address()?;
        assert_eq!(last, Some(addr3));

        let addr4 = wallet.get_or_generate_last_address()?;
        assert_eq!(addr3, addr4);

        // Clean up
        let _unused = std::fs::remove_dir_all(&test_dir);
        Ok(())
    }

    /// Reference vector of BIP39 for the passphrase `TREZOR`
    #[test]
    fn mnemonic_passphrase_changes_the_seed() -> anyhow::Result<()> {
        const MNEMONIC: &str = "abandon abandon abandon abandon abandon \
            abandon abandon abandon abandon abandon abandon about";
        let seed: [u8; 64] = const_hex::decode_to_array(
            "c55257c360c07c72029aebc1b53c05ed0362ada38ead3e3e9efa3708e5349553\
             1f09a6987599d18264c1e1c92f2cf141630c7a3c4ab7c81b2f001698e7463b04",
        )?;
        let dir = temp_dir::TempDir::new()?;
        let wallet = Wallet::new(dir.path())?;
        wallet.set_seed_from_mnemonic(MNEMONIC, "TREZOR")?;
        wallet.set_seed(&seed)?;
        assert!(matches!(
            wallet.set_seed_from_mnemonic(MNEMONIC, ""),
            Err(Error::SeedAlreadyExists)
        ));
        Ok(())
    }

    fn regular_outpoint(vout: u32) -> OutPoint {
        OutPoint::Regular {
            txid: [vout as u8; 32].into(),
            vout,
        }
    }

    fn swap_pending_output(value: u64) -> Output {
        Output {
            address: Address([0x42; 20]),
            content: OutputContent::SwapPending {
                value: bitcoin::Amount::from_sat(value),
                swap_id: [0x17; 32],
            },
        }
    }

    /// A `SwapPending` output whose swap was cancelled or expired is unlocked
    /// in the node state, and must be spendable again.
    #[test]
    fn select_coins_spends_unlocked_swap_pending_output() -> anyhow::Result<()>
    {
        let dir = temp_dir::TempDir::new()?;
        let wallet = Wallet::new(dir.path())?;
        wallet.put_utxos(
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::from([(regular_outpoint(0), swap_pending_output(1000))]),
        )?;
        let selected = wallet.select_coins_with_filter(
            0,
            0,
            bitcoin::Amount::from_sat(1000),
            false,
            |_| false,
        )?;
        assert_eq!(selected.coins.len(), 1);
        assert_eq!(selected.total, bitcoin::Amount::from_sat(1000));
        Ok(())
    }

    /// A `SwapPending` output that is still locked to an in-flight swap may
    /// only be spent by a SwapClaim, so coin selection must skip it.
    #[test]
    fn select_coins_skips_locked_swap_pending_output() -> anyhow::Result<()> {
        let dir = temp_dir::TempDir::new()?;
        let wallet = Wallet::new(dir.path())?;
        wallet.put_utxos(
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::from([(regular_outpoint(0), swap_pending_output(1000))]),
        )?;
        assert!(matches!(
            wallet.select_coins_with_filter(
                0,
                0,
                bitcoin::Amount::from_sat(1000),
                false,
                |_| true
            ),
            Err(Error::NotEnoughFunds { .. })
        ));
        Ok(())
    }

    // Balance must only count coins that `select_coins` can spend.
    #[test]
    fn test_balance_excludes_immature() -> anyhow::Result<()> {
        use bitcoin::hashes::Hash as _;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let test_dir = std::env::temp_dir()
            .join(format!("coinshift_test_wallet_maturity_{nanos}"));
        let wallet = Wallet::new(&test_dir)?;

        let sats = bitcoin::Amount::from_sat;
        let value_output = |amount| Output {
            address: Address::ALL_ZEROS,
            content: OutputContent::Value(amount),
        };
        let coinbase_txid = CoinbaseTxid::from([1u8; 32]);
        let deposit_txid = bitcoin::Txid::from_byte_array([2u8; 32]);
        let coinbase = OutPoint::Coinbase {
            txid: coinbase_txid,
            vout: 0,
        };
        let deposit = OutPoint::Deposit(bitcoin::OutPoint {
            txid: deposit_txid,
            vout: 0,
        });
        let regular = OutPoint::Regular {
            txid: [3u8; 32].into(),
            vout: 0,
        };
        let withdrawal = OutPoint::Regular {
            txid: [4u8; 32].into(),
            vout: 0,
        };
        let withdrawal_output = Output {
            address: Address::ALL_ZEROS,
            content: OutputContent::Withdrawal {
                value: sats(8_000),
                main_fee: sats(0),
                main_address: "1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2".parse()?,
            },
        };
        wallet.put_utxos(
            &HashMap::from([(coinbase_txid, 10)]),
            &HashMap::from([(deposit_txid, 100)]),
            &HashMap::from([
                (coinbase, value_output(sats(1_000))),
                (deposit, value_output(sats(5_000))),
                (regular, value_output(sats(2_000))),
                (withdrawal, withdrawal_output),
            ]),
        )?;

        // Coinbase and deposit both immature
        let balance = wallet.get_balance(20, 120, false)?;
        assert_eq!(balance.total, sats(16_000));
        assert_eq!(balance.available, sats(2_000));
        assert!(matches!(
            wallet.select_coins(20, 120, sats(3_000), false),
            Err(Error::NotEnoughFunds { .. })
        ));
        assert_eq!(
            wallet.select_coins(20, 120, sats(2_000), false)?.total,
            sats(2_000)
        );

        // Deposit mature, coinbase not yet
        let balance = wallet.get_balance(59, 150, false)?;
        assert_eq!(balance.available, sats(7_000));

        // Everything mature; withdrawal output never available
        let balance = wallet.get_balance(60, 150, false)?;
        assert_eq!(balance.total, sats(16_000));
        assert_eq!(balance.available, sats(8_000));
        assert_eq!(
            wallet.select_coins(60, 150, sats(8_000), false)?.total,
            sats(8_000)
        );

        // A coinbase with no recorded height reads as pending, not an error
        let orphan = OutPoint::Coinbase {
            txid: CoinbaseTxid::from([5u8; 32]),
            vout: 0,
        };
        wallet.put_utxos(
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::from([(orphan, value_output(sats(500)))]),
        )?;
        let balance = wallet.get_balance(60, 150, false)?;
        assert_eq!(balance.total, sats(16_500));
        assert_eq!(balance.available, sats(8_000));
        assert_eq!(
            wallet.select_coins(60, 150, sats(8_000), false)?.total,
            sats(8_000)
        );

        let _unused = std::fs::remove_dir_all(&test_dir);
        Ok(())
    }

    /// A block that disconnects takes an output off the chain without a
    /// spend, and it takes the utreexo leaf with it. The confirmed row must go
    /// too, so the output moves to the unconfirmed side, where the proof code
    /// leaves it out.
    #[test]
    fn a_disconnected_output_leaves_the_confirmed_table() -> anyhow::Result<()>
    {
        use crate::types::OutputContent;

        let temp_dir = temp_dir::TempDir::with_prefix(format!(
            "wallet-disconnect-{}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos(),
            std::process::id()
        ))?;
        let wallet = Wallet::new(temp_dir.path())?;
        wallet.set_seed(&[0x99; 64])?;
        let address = wallet.get_new_address()?;
        let outpoint = OutPoint::Regular {
            txid: crate::types::hash(&[0u8; 32]).into(),
            vout: 0,
        };
        let output = Output {
            address,
            content: OutputContent::Value(bitcoin::Amount::from_sat(10_000)),
        };
        let held = HashMap::from([(outpoint, output.clone())]);

        wallet.sync_confirmed(&HashMap::new(), &HashMap::new(), &held, &[])?;
        anyhow::ensure!(wallet.get_utxos()?.len() == 1);

        // The chain drops the output, and no block spends it.
        wallet.sync_confirmed(
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &[],
        )?;
        anyhow::ensure!(
            wallet.get_utxos()?.is_empty(),
            "the confirmed row must go when the chain drops the output",
        );

        // The transaction that made it sits in the mempool again.
        wallet.set_mempool_view(&held, &HashSet::new())?;
        let balance = wallet.get_balance(0, 0, true)?;
        anyhow::ensure!(
            balance.unconfirmed == bitcoin::Amount::from_sat(10_000),
            "the output reads as unconfirmed, got {balance:?}",
        );
        anyhow::ensure!(
            balance.total == bitcoin::Amount::from_sat(10_000),
            "the wallet counts the output one time, got {balance:?}",
        );
        anyhow::ensure!(
            balance.available == bitcoin::Amount::from_sat(10_000),
            "the wallet may take it, got {balance:?}",
        );

        // With the option off the value still shows, and the wallet may not
        // take it. Bitcoin Core reports such value the same way.
        let balance = wallet.get_balance(0, 0, false)?;
        anyhow::ensure!(
            balance.unconfirmed == bitcoin::Amount::from_sat(10_000)
                && balance.total == bitcoin::Amount::from_sat(10_000),
            "the value stays visible, got {balance:?}",
        );
        anyhow::ensure!(
            balance.available == bitcoin::Amount::ZERO,
            "the wallet may not take it, got {balance:?}",
        );
        anyhow::ensure!(
            wallet
                .select_coins(0, 0, bitcoin::Amount::from_sat(1_000), false)
                .is_err(),
            "coin selection must refuse the unconfirmed coin",
        );

        // With the option on the wallet takes it, and marks it unconfirmed so
        // the proof leaves it out.
        let selected = wallet.select_coins(
            0,
            0,
            bitcoin::Amount::from_sat(1_000),
            true,
        )?;
        anyhow::ensure!(
            selected.unconfirmed.contains(&outpoint),
            "the wallet takes the coin and marks it unconfirmed",
        );
        Ok(())
    }
}
