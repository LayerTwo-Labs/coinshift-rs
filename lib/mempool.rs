use std::{collections::VecDeque, path::PathBuf};

use fallible_iterator::FallibleIterator as _;
use heed::types::SerdeBincode;
use sneed::{
    DatabaseUnique, DbError, EnvError, RoTxn, RwTxn, RwTxnError, UnitKey, db,
};

use crate::types::{
    Accumulator, AuthorizedTransaction, OutPoint, Txid, UtreexoError, VERSION,
    Version,
};

#[allow(clippy::duplicated_attributes)]
#[derive(Debug, thiserror::Error, transitive::Transitive)]
#[transitive(from(db::error::TryGet, DbError))]
pub enum Error {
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
    #[error(transparent)]
    Utreexo(#[from] UtreexoError),
    #[error("can't add transaction, utxo double spent")]
    UtxoDoubleSpent,
}

#[derive(Clone)]
pub struct MemPool {
    pub transactions:
        DatabaseUnique<SerdeBincode<Txid>, SerdeBincode<AuthorizedTransaction>>,
    pub spent_utxos: DatabaseUnique<SerdeBincode<OutPoint>, SerdeBincode<Txid>>,
    _version: DatabaseUnique<UnitKey, SerdeBincode<Version>>,
}

impl MemPool {
    pub const NUM_DBS: u32 = 3;

    pub fn new<Tls>(env: &sneed::Env<Tls>) -> Result<Self, Error> {
        let mut rwtxn = env.write_txn().map_err(EnvError::from)?;
        let transactions =
            DatabaseUnique::create(env, &mut rwtxn, "transactions")
                .map_err(EnvError::from)?;
        let spent_utxos =
            DatabaseUnique::create(env, &mut rwtxn, "spent_utxos")
                .map_err(EnvError::from)?;
        let version =
            DatabaseUnique::create(env, &mut rwtxn, "mempool_version")
                .map_err(EnvError::from)?;
        match version.try_get(&rwtxn, &())? {
            Some(db_version)
                if db_version
                    < Version {
                        major: 0,
                        minor: 18,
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
        rwtxn.commit().map_err(RwTxnError::from)?;
        Ok(Self {
            transactions,
            spent_utxos,
            _version: version,
        })
    }

    pub fn put(
        &self,
        txn: &mut RwTxn,
        transaction: &AuthorizedTransaction,
    ) -> Result<(), Error> {
        let txid = transaction.transaction.txid();
        tracing::debug!("adding transaction {txid} to mempool");
        for (outpoint, _) in &transaction.transaction.inputs {
            if self
                .spent_utxos
                .try_get(txn, outpoint)
                .map_err(DbError::from)?
                .is_some()
            {
                return Err(Error::UtxoDoubleSpent);
            }
            self.spent_utxos
                .put(txn, outpoint, &txid)
                .map_err(DbError::from)?;
        }
        self.transactions
            .put(txn, &txid, transaction)
            .map_err(DbError::from)?;
        Ok(())
    }

    pub fn delete(&self, rwtxn: &mut RwTxn, txid: Txid) -> Result<(), Error> {
        let mut pending_deletes = VecDeque::from([txid]);
        while let Some(txid) = pending_deletes.pop_front() {
            if let Some(tx) = self
                .transactions
                .try_get(rwtxn, &txid)
                .map_err(DbError::from)?
            {
                for (outpoint, _) in &tx.transaction.inputs {
                    self.spent_utxos
                        .delete(rwtxn, outpoint)
                        .map_err(DbError::from)?;
                }
                self.transactions
                    .delete(rwtxn, &txid)
                    .map_err(DbError::from)?;
                for vout in 0..tx.transaction.outputs.len() {
                    let outpoint = OutPoint::Regular {
                        txid,
                        vout: vout as u32,
                    };
                    if let Some(child_txid) = self
                        .spent_utxos
                        .try_get(rwtxn, &outpoint)
                        .map_err(DbError::from)?
                    {
                        pending_deletes.push_back(child_txid);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn take(
        &self,
        rotxn: &RoTxn,
        number: usize,
    ) -> Result<Vec<AuthorizedTransaction>, Error> {
        self.transactions
            .iter(rotxn)
            .map_err(DbError::from)?
            .take(number)
            .map(|(_, transaction)| Ok(transaction))
            .collect()
            .map_err(|err| DbError::from(err).into())
    }

    pub fn take_all(
        &self,
        rotxn: &RoTxn,
    ) -> Result<Vec<AuthorizedTransaction>, Error> {
        self.transactions
            .iter(rotxn)
            .map_err(DbError::from)?
            .map(|(_, transaction)| Ok(transaction))
            .collect()
            .map_err(|err| DbError::from(err).into())
    }

    /// regenerate utreexo proofs for all txs in the mempool
    ///
    /// A transaction whose inputs can no longer be proven against the
    /// accumulator (eg. because they were spent by a just-connected block via
    /// a conflicting transaction) is no longer valid. Such a transaction is
    /// evicted from the mempool, along with its descendants, rather than
    /// propagating an error that would abort block connect/disconnect.
    pub fn regenerate_proofs(
        &self,
        rwtxn: &mut RwTxn,
        accumulator: &Accumulator,
    ) -> Result<(), Error> {
        let txids: Vec<_> = self
            .transactions
            .iter_keys(rwtxn)
            .map_err(DbError::from)?
            .collect()
            .map_err(DbError::from)?;
        for txid in txids {
            // The tx may already have been evicted as a descendant of an
            // earlier invalidated tx.
            let Some(mut tx) = self
                .transactions
                .try_get(rwtxn, &txid)
                .map_err(DbError::from)?
            else {
                continue;
            };
            let targets: Vec<_> = tx
                .transaction
                .inputs
                .iter()
                .map(|(_, utxo_hash)| utxo_hash.into())
                .collect();
            match accumulator.prove(&targets) {
                Ok(proof) => {
                    tx.transaction.proof = proof;
                    self.transactions
                        .put(rwtxn, &txid, &tx)
                        .map_err(DbError::from)?;
                }
                Err(_) => {
                    tracing::debug!(
                        "evicting mempool transaction {txid}: inputs no \
                         longer in accumulator"
                    );
                    let () = self.delete(rwtxn, txid)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod p2p_validation_bypass_tests {
    use bitcoin::Amount;
    use heed::EnvOpenOptions;

    use super::MemPool;
    use crate::authorization::{
        Authorization, BatchVerificationContext, SigningKey, VerifyingKey,
        get_address, sign,
    };
    use crate::state::State;
    use crate::types::{
        Accumulator, AccumulatorDiff, Address, OutPoint, OutPointKey, Output,
        OutputContent, PointedOutput, Transaction, Txid, hash,
    };

    fn signing_key(seed: u8) -> SigningKey {
        let scalar = curve25519_dalek::Scalar::from_bytes_mod_order([seed; 32]);
        SigningKey::from_scalar(scalar).expect("non-zero scalar")
    }

    fn temp_env() -> sneed::Env {
        let dir = std::env::temp_dir()
            .join(format!("coinshift-p2p-test-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).expect("create temp env dir");
        let mut opts = EnvOpenOptions::new();
        opts.map_size(16 * 1024 * 1024)
            .max_dbs(State::NUM_DBS + MemPool::NUM_DBS + 4);
        unsafe { sneed::Env::open(&opts, &dir) }.expect("open env")
    }

    #[test]
    fn p2p_path_accepts_transaction_that_validation_rejects() {
        let env = temp_env();
        let state = State::new(&env).expect("State::new");
        let mempool = MemPool::new(&env).expect("MemPool::new");

        let victim = signing_key(1);
        let victim_addr: Address = get_address(VerifyingKey::from(&victim));
        let funding_outpoint = OutPoint::Regular {
            txid: Txid([7u8; 32]),
            vout: 0,
        };
        let funded_output = Output {
            address: victim_addr,
            content: OutputContent::Value(Amount::from_sat(100_000)),
        };
        let utxo_hash = hash(&PointedOutput {
            outpoint: funding_outpoint,
            output: funded_output.clone(),
        });
        {
            let mut rwtxn = env.write_txn().expect("write txn");
            state
                .utxos
                .put(
                    &mut rwtxn,
                    &OutPointKey::from(funding_outpoint),
                    &funded_output,
                )
                .expect("put utxo");
            let mut acc: Accumulator =
                state.get_accumulator(&rwtxn).expect("get accumulator");
            let mut diff = AccumulatorDiff::default();
            diff.insert(utxo_hash.into());
            acc.apply_diff(diff).expect("apply diff");
            state
                .utreexo_accumulator
                .put(&mut rwtxn, &(), &acc)
                .expect("put accumulator");
            rwtxn.commit().expect("commit funding");
        }

        let tx = Transaction {
            inputs: vec![(funding_outpoint, utxo_hash)],
            outputs: vec![Output {
                address: get_address(VerifyingKey::from(&signing_key(2))),
                content: OutputContent::Value(Amount::from_sat(90_000)),
            }],
            ..Default::default()
        };

        let attacker = signing_key(2);
        let forged = Authorization {
            verifying_key: VerifyingKey::from(&victim),
            signature: sign(rand::rng(), &attacker, &tx).expect("sign"),
        };
        let mut authd_tx = crate::types::AuthorizedTransaction {
            transaction: tx,
            authorizations: vec![forged],
        };

        {
            let rotxn = env.read_txn().expect("read txn");
            let batch_verification_ctxt =
                BatchVerificationContext::new(&mut rand::rng());
            let result = state.validate_transaction(
                &rotxn,
                &batch_verification_ctxt,
                &authd_tx,
            );
            assert!(
                result.is_err(),
                "validator must reject the forged-sig tx: {result:?}"
            );
            assert!(
                format!("{result:?}").to_lowercase().contains("authoriz"),
                "rejection must be an authorization error, got {result:?}"
            );
        }

        {
            let mut rwtxn = env.write_txn().expect("write txn");
            state
                .regenerate_proof(&rwtxn, &mut authd_tx.transaction)
                .expect("regenerate_proof accepted the forged tx");
            mempool
                .put(&mut rwtxn, &authd_tx)
                .expect("mempool.put accepted the invalid tx (the bug)");
            rwtxn.commit().expect("commit mempool");
        }

        {
            let rotxn = env.read_txn().expect("read txn");
            let in_mempool = mempool.take_all(&rotxn).expect("take_all");
            assert_eq!(
                in_mempool.len(),
                1,
                "the forged-signature tx must be sitting in the mempool"
            );
            assert_eq!(
                in_mempool[0].transaction.txid(),
                authd_tx.transaction.txid(),
            );
        }
    }
}
