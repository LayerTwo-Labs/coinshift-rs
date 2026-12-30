//! Search of L1 blocks for the payments of pending swaps
//!
//! The result is local to this node: it tells the node when to claim. A
//! `SwapClaim` carries its own proof of the L1 payment.

use std::collections::HashMap;

use fallible_iterator::FallibleIterator as _;
use sneed::{Env, EnvError, RoTxn, RwTxnError};

use crate::{
    archive::Archive,
    node::Error,
    parent_chain_rpc::{ParentChainRpcClient, RpcConfig},
    state::{self, State, l1_proof},
    types::{
        Address, Swap, SwapId, SwapState, SwapTxId,
        proto::mainchain::BlockHeaderInfo,
    },
    util::ErrorChain,
};

/// Position of the search. A new value starts at the creation of each swap.
#[derive(Debug, Default)]
pub struct L1PaymentSearch {
    /// Last searched L1 block for each pending swap
    last_searched: HashMap<SwapId, bitcoin::BlockHash>,
}

struct SearchedSwap {
    swap: Swap,
    /// While a reservation is live, only this address can claim
    reserved_for: Option<Address>,
}

impl SearchedSwap {
    fn new(
        rotxn: &RoTxn,
        state: &State,
        swap: Swap,
    ) -> Result<Option<Self>, Error> {
        let reserved_for = state
            .live_swap_reservation(rotxn, &swap)?
            .map(|reservation| reservation.claimer);
        let is_searched = match swap.state {
            SwapState::Pending => true,
            // Another address can pay before the reservation
            SwapState::WaitingConfirmations(..) | SwapState::ReadyToClaim => {
                reserved_for.is_some_and(|reserved_for| {
                    swap.l2_claimer_address != Some(reserved_for)
                })
            }
            SwapState::Completed | SwapState::Cancelled => false,
        };
        Ok(is_searched.then_some(Self { swap, reserved_for }))
    }

    fn can_claim(&self, claimer: Address) -> bool {
        self.reserved_for
            .is_none_or(|reserved_for| reserved_for == claimer)
    }
}

struct Batch {
    swaps: HashMap<SwapId, SearchedSwap>,
    /// In ascending order
    blocks: Vec<BlockHeaderInfo>,
    /// Height of the L1 block that the confirmations count from
    anchor_height: u32,
}

struct Payment {
    swap_id: SwapId,
    txid: bitcoin::Txid,
    claimer: Address,
}

fn find_payments(
    block: &bitcoin::Block,
    swaps: &HashMap<SwapId, SearchedSwap>,
) -> Vec<Payment> {
    block
        .txdata
        .iter()
        .filter_map(|tx| {
            let (swap_id, _) = l1_proof::find_commitment(tx)?;
            let swap = swaps.get(&swap_id)?;
            let txid = tx.compute_txid();
            match l1_proof::check_payment(tx, &swap.swap) {
                Ok(claimer) if swap.can_claim(claimer) => Some(Payment {
                    swap_id,
                    txid,
                    claimer,
                }),
                Ok(claimer) => {
                    tracing::info!(
                        %swap_id,
                        l1_txid = %txid,
                        %claimer,
                        "L1 payment is not from the address that reserved the \
                         swap"
                    );
                    None
                }
                Err(err) => {
                    let err = ErrorChain::new(&err);
                    tracing::info!(
                        %swap_id,
                        l1_txid = %txid,
                        "L1 payment cannot claim the swap: {err:#}"
                    );
                    None
                }
            }
        })
        .collect()
}

fn record_payments(
    env: &Env<heed::WithoutTls>,
    state: &State,
    payments: Vec<Payment>,
    confirmations: u32,
) -> Result<(), Error> {
    let mut rwtxn = env.write_txn().map_err(EnvError::from)?;
    let (Some(block_hash), Some(block_height)) =
        (state.try_get_tip(&rwtxn)?, state.try_get_height(&rwtxn)?)
    else {
        return Ok(());
    };
    for Payment {
        swap_id,
        txid,
        claimer,
    } in payments
    {
        // A sidechain block can change the swap during the L1 query
        let Some(swap) = state.get_swap(&rwtxn, &swap_id)? else {
            continue;
        };
        let Some(swap) = SearchedSwap::new(&rwtxn, state, swap)? else {
            continue;
        };
        if !swap.can_claim(claimer) {
            continue;
        }
        let () = state.reset_swap_l1_payment(&mut rwtxn, &swap.swap)?;
        match state.update_swap_l1_txid(
            &mut rwtxn,
            &swap_id,
            SwapTxId::from_bitcoin_txid(&txid),
            confirmations,
            None,
            Some(claimer),
            block_hash,
            block_height,
        ) {
            Ok(()) => tracing::info!(
                %swap_id,
                l1_txid = %txid,
                confirmations,
                "Found the L1 payment of a swap"
            ),
            // The user can set the L1 txid of a swap by hand
            Err(state::Error::L1TxidAlreadyUsed {
                existing_swap_id, ..
            }) => tracing::warn!(
                %swap_id,
                %existing_swap_id,
                l1_txid = %txid,
                "Another swap has the L1 payment of this swap"
            ),
            Err(err) => return Err(err.into()),
        }
    }
    rwtxn.commit().map_err(RwTxnError::from)?;
    Ok(())
}

impl L1PaymentSearch {
    /// The next L1 blocks to search, if there are any. The search ends at the
    /// `prev_main_hash` of the sidechain tip, because the confirmations of a
    /// claim count from there.
    fn next_batch(
        &mut self,
        rotxn: &RoTxn,
        archive: &Archive,
        state: &State,
    ) -> Result<Option<Batch>, Error> {
        /// Keeps each call short, so that the app can stop during a search
        const MAX_BLOCKS: usize = 10;

        let parent_chain = state.swap_parent_chain();
        let mut swaps = HashMap::<SwapId, SearchedSwap>::new();
        for swap in state.load_all_swaps(rotxn)? {
            if swap.parent_chain != parent_chain {
                continue;
            }
            if let Some(swap) = SearchedSwap::new(rotxn, state, swap)? {
                swaps.insert(swap.swap.id, swap);
            }
        }
        // A swap that a reorg makes pending again starts from its creation
        self.last_searched
            .retain(|swap_id, _| swaps.contains_key(swap_id));
        let Some(tip) = state.try_get_tip(rotxn)? else {
            return Ok(None);
        };
        let tip_height = archive.get_height(rotxn, tip)?;
        let anchor = archive.get_header(rotxn, tip)?.prev_main_hash;
        let anchor_height = archive.get_main_height(rotxn, anchor)?;

        let mut start_height = None;
        for SearchedSwap { swap, .. } in swaps.values() {
            let swap_start_height = match self.last_searched.get(&swap.id) {
                Some(last_searched) => {
                    let common_ancestor = archive.last_common_main_ancestor(
                        rotxn,
                        *last_searched,
                        anchor,
                    )?;
                    archive.get_main_height(rotxn, common_ancestor)? + 1
                }
                None => {
                    let creation_block = archive.get_nth_ancestor(
                        rotxn,
                        tip,
                        tip_height - swap.created_at_height,
                    )?;
                    let creation_header =
                        archive.get_header(rotxn, creation_block)?;
                    archive.get_main_height(
                        rotxn,
                        creation_header.prev_main_hash,
                    )?
                }
            };
            start_height =
                Some(start_height.map_or(swap_start_height, |height: u32| {
                    height.min(swap_start_height)
                }));
        }
        let Some(start_height) = start_height else {
            return Ok(None);
        };
        // A claim cannot use a payment that is older
        let start_height = start_height.max(
            (anchor_height + 1)
                .saturating_sub(parent_chain.max_l1_tx_age_blocks()),
        );
        if start_height > anchor_height {
            return Ok(None);
        }
        let blocks = archive
            .main_ancestor_header_infos_rev(rotxn, anchor, start_height)
            .take(MAX_BLOCKS)
            .collect()?;
        Ok(Some(Batch {
            swaps,
            blocks,
            anchor_height,
        }))
    }

    pub(in crate::node) fn search_next(
        &mut self,
        env: &Env<heed::WithoutTls>,
        archive: &Archive,
        state: &State,
        rpc_config: RpcConfig,
    ) -> Result<bool, Error> {
        let batch = {
            let rotxn = env.read_txn().map_err(EnvError::from)?;
            self.next_batch(&rotxn, archive, state)?
        };
        let Some(Batch {
            swaps,
            blocks,
            anchor_height,
        }) = batch
        else {
            return Ok(false);
        };
        let client = ParentChainRpcClient::new(rpc_config);
        let mut last_height = None;
        for block_info in blocks {
            let block_hash = block_info.block_hash.get();
            let block = match client.get_block(&block_hash) {
                Ok(block) => block,
                // The L1 node can be down; the next search tries again.
                Err(err) => {
                    let err = ErrorChain::new(&err);
                    tracing::debug!(
                        %block_hash,
                        "Unable to get L1 block: {err:#}"
                    );
                    return Ok(false);
                }
            };
            let payments = find_payments(&block, &swaps);
            if !payments.is_empty() {
                let confirmations = anchor_height - block_info.height + 1;
                let () = record_payments(env, state, payments, confirmations)?;
            }
            self.last_searched
                .extend(swaps.keys().map(|swap_id| (*swap_id, block_hash)));
            last_height = Some(block_info.height);
        }
        Ok(last_height.is_some_and(|height| height < anchor_height))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead as _, Read as _, Write as _},
        sync::Arc,
    };

    use bitcoin::hashes::Hash as _;
    use parking_lot::Mutex;

    use super::*;
    use crate::{
        state::l1_proof::{
            payment_commitment_script,
            test_support::{block_with, header_info, payment},
        },
        types::{
            BlockHash, Header, MerkleRoot, Network, ParentChainType,
            SwapDirection, proto::mainchain::BlockInfo,
        },
    };

    const CLAIMER: Address = Address([7; 20]);
    const L1_AMOUNT: bitcoin::Amount = bitcoin::Amount::from_sat(40_000);
    const L1_RECIPIENT: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
    const SWAP_ID: SwapId = SwapId([8; 32]);

    #[derive(Default)]
    struct L1Node {
        blocks: HashMap<String, bitcoin::Block>,
        /// Block hash in each `getblock` request
        requests: Vec<String>,
    }

    impl L1Node {
        fn respond(&mut self, request: &serde_json::Value) -> String {
            assert_eq!(request["method"], "getblock");
            let block_hash =
                request["params"][0].as_str().unwrap_or_default().to_owned();
            let response = match self.blocks.get(&block_hash) {
                Some(block) => serde_json::json!({
                    "result": bitcoin::consensus::encode::serialize_hex(block),
                }),
                None => serde_json::json!({
                    "error": { "code": -5, "message": "Block not found" },
                }),
            };
            self.requests.push(block_hash);
            response.to_string()
        }

        fn serve(l1_node: Arc<Mutex<Self>>) -> anyhow::Result<RpcConfig> {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let url = format!("http://{}", listener.local_addr()?);
            let serve = move || -> anyhow::Result<()> {
                for stream in listener.incoming() {
                    let mut reader = std::io::BufReader::new(stream?);
                    let mut content_length = 0;
                    let mut line = String::new();
                    while reader.read_line(&mut line)? > 2 {
                        if let Some(len) =
                            line.to_lowercase().strip_prefix("content-length:")
                        {
                            content_length = len.trim().parse()?;
                        }
                        line.clear();
                    }
                    let mut body = vec![0; content_length];
                    reader.read_exact(&mut body)?;
                    let response =
                        l1_node.lock().respond(&serde_json::from_slice(&body)?);
                    write!(
                        reader.get_mut(),
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{response}",
                        response.len(),
                    )?;
                }
                Ok(())
            };
            std::thread::spawn(serve);
            Ok(RpcConfig {
                url,
                user: String::new(),
                password: String::new(),
            })
        }
    }

    struct Fixture {
        _temp_dir: temp_dir::TempDir,
        env: Env<heed::WithoutTls>,
        archive: Archive,
        state: State,
        l1_node: Arc<Mutex<L1Node>>,
        rpc_config: RpcConfig,
        search: L1PaymentSearch,
    }

    impl Fixture {
        fn new() -> anyhow::Result<Self> {
            let temp_dir = temp_dir::TempDir::new()?;
            let mut opts = heed::EnvOpenOptions::new().read_txn_without_tls();
            opts.map_size(64 * 1024 * 1024)
                .max_dbs(Archive::NUM_DBS + State::NUM_DBS);
            let env = unsafe { Env::open(&opts, temp_dir.path()) }?;
            let state = State::new(&env, Network::Regtest)?;
            let archive = Archive::new(&env)?;
            let l1_node = Arc::new(Mutex::new(L1Node::default()));
            let rpc_config = L1Node::serve(l1_node.clone())?;
            Ok(Self {
                _temp_dir: temp_dir,
                env,
                archive,
                state,
                l1_node,
                rpc_config,
                search: L1PaymentSearch::default(),
            })
        }

        fn connect_l1_block(
            &self,
            prev: bitcoin::BlockHash,
            tx: bitcoin::Transaction,
        ) -> anyhow::Result<bitcoin::BlockHash> {
            let mut rwtxn = self.env.write_txn()?;
            let height = self
                .archive
                .try_get_main_height(&rwtxn, prev)?
                .map_or(0, |height| height + 1);
            let block = block_with(prev, tx);
            let info = header_info(&block, height);
            let () = self.archive.put_main_header_info(&mut rwtxn, &info)?;
            let () = self.archive.put_main_block_info(
                &mut rwtxn,
                info.block_hash,
                &BlockInfo::default(),
            )?;
            rwtxn.commit()?;
            let block_hash = block.block_hash();
            self.l1_node
                .lock()
                .blocks
                .insert(block_hash.to_string(), block);
            Ok(block_hash)
        }

        /// L1 blocks that do not pay a swap. `salt` makes the blocks of a fork
        /// different.
        fn connect_l1_blocks(
            &self,
            mut prev: bitcoin::BlockHash,
            count: u32,
            salt: u64,
        ) -> anyhow::Result<Vec<bitcoin::BlockHash>> {
            let mut block_hashes = Vec::new();
            for _ in 0..count {
                let tx = payment(
                    &l1_recipient()?,
                    bitcoin::Amount::from_sat(salt),
                    None,
                );
                prev = self.connect_l1_block(prev, tx)?;
                block_hashes.push(prev);
            }
            Ok(block_hashes)
        }

        fn connect_l2_block(
            &self,
            prev_main_hash: bitcoin::BlockHash,
        ) -> anyhow::Result<Header> {
            let mut rwtxn = self.env.write_txn()?;
            let header = Header {
                merkle_root: MerkleRoot::from([7; 32]),
                prev_side_hash: self.state.try_get_tip(&rwtxn)?,
                prev_main_hash,
                roots: Vec::new(),
            };
            let () = self.archive.put_header(&mut rwtxn, &header)?;
            let () = self.state.connect_header(&mut rwtxn, &header)?;
            rwtxn.commit()?;
            Ok(header)
        }

        /// Add a swap that the sidechain tip creates
        fn create_swap(
            &self,
            id: SwapId,
            l2_recipient: Option<Address>,
        ) -> anyhow::Result<()> {
            let mut rwtxn = self.env.write_txn()?;
            let height = self
                .state
                .try_get_height(&rwtxn)?
                .ok_or_else(|| anyhow::anyhow!("no tip"))?;
            let swap = Swap::new(
                id,
                SwapDirection::L2ToL1,
                ParentChainType::Regtest,
                SwapTxId::Hash32([0; 32]),
                Some(2),
                l2_recipient,
                bitcoin::Amount::from_sat(50_000),
                L1_RECIPIENT.to_owned(),
                L1_AMOUNT,
                height,
                None,
                None,
            );
            let () = self.state.save_swap(&mut rwtxn, &swap)?;
            rwtxn.commit()?;
            Ok(())
        }

        /// Reserve a swap for `CLAIMER` in the sidechain tip
        fn reserve_swap(&self, id: SwapId) -> anyhow::Result<()> {
            let mut rwtxn = self.env.write_txn()?;
            let height = self
                .state
                .try_get_height(&rwtxn)?
                .ok_or_else(|| anyhow::anyhow!("no tip"))?;
            let () =
                self.state.reserve_swap(&mut rwtxn, &id, CLAIMER, height)?;
            rwtxn.commit()?;
            Ok(())
        }

        fn swap(&self, id: SwapId) -> anyhow::Result<Swap> {
            let rotxn = self.env.read_txn()?;
            self.state
                .get_swap(&rotxn, &id)?
                .ok_or_else(|| anyhow::anyhow!("no swap"))
        }

        fn search_next(&mut self) -> anyhow::Result<bool> {
            let more_blocks = self.search.search_next(
                &self.env,
                &self.archive,
                &self.state,
                self.rpc_config.clone(),
            )?;
            Ok(more_blocks)
        }

        fn take_requests(&self) -> Vec<String> {
            std::mem::take(&mut self.l1_node.lock().requests)
        }
    }

    fn l1_recipient() -> anyhow::Result<bitcoin::Address> {
        let address = L1_RECIPIENT
            .parse::<bitcoin::Address<_>>()?
            .require_network(bitcoin::Network::Regtest)?;
        Ok(address)
    }

    fn swap_payment(swap_id: SwapId) -> anyhow::Result<bitcoin::Transaction> {
        swap_payment_by(swap_id, CLAIMER)
    }

    fn swap_payment_by(
        swap_id: SwapId,
        claimer: Address,
    ) -> anyhow::Result<bitcoin::Transaction> {
        Ok(payment(
            &l1_recipient()?,
            L1_AMOUNT,
            Some(payment_commitment_script(&swap_id, &claimer)),
        ))
    }

    fn to_strings(block_hashes: &[bitcoin::BlockHash]) -> Vec<String> {
        block_hashes.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn finds_a_payment_that_commits_to_the_swap() -> anyhow::Result<()> {
        let mut fx = Fixture::new()?;
        let genesis =
            fx.connect_l1_blocks(bitcoin::BlockHash::all_zeros(), 1, 1)?[0];
        drop(fx.connect_l2_block(genesis)?);
        fx.create_swap(SWAP_ID, None)?;
        let tx = swap_payment(SWAP_ID)?;
        let paid = fx.connect_l1_block(genesis, tx.clone())?;

        assert!(!fx.search_next()?);
        assert_eq!(fx.swap(SWAP_ID)?.state, SwapState::Pending);

        let tip: BlockHash = fx.connect_l2_block(paid)?.hash();
        assert!(!fx.search_next()?);
        let swap = fx.swap(SWAP_ID)?;
        assert_eq!(swap.state, SwapState::WaitingConfirmations(1, 2));
        assert_eq!(swap.l1_txid.to_hex(), tx.compute_txid().to_string());
        assert_eq!(swap.l2_claimer_address, Some(CLAIMER));
        assert_eq!(swap.l1_txid_validated_at_block_hash, Some(tip));
        Ok(())
    }

    #[test]
    fn ignores_a_payment_that_cannot_claim_the_swap() -> anyhow::Result<()> {
        let recipient = l1_recipient()?;
        let commitment = Some(payment_commitment_script(&SWAP_ID, &CLAIMER));
        let underpaid = L1_AMOUNT - bitcoin::Amount::from_sat(1);
        for (l2_recipient, tx) in [
            (None, payment(&recipient, L1_AMOUNT, None)),
            (None, swap_payment(SwapId([99; 32]))?),
            (None, payment(&recipient, underpaid, commitment)),
            (Some(Address([3; 20])), swap_payment(SWAP_ID)?),
        ] {
            let mut fx = Fixture::new()?;
            let genesis =
                fx.connect_l1_blocks(bitcoin::BlockHash::all_zeros(), 1, 1)?[0];
            drop(fx.connect_l2_block(genesis)?);
            fx.create_swap(SWAP_ID, l2_recipient)?;
            let block_hash = fx.connect_l1_block(genesis, tx)?;
            drop(fx.connect_l2_block(block_hash)?);
            assert!(!fx.search_next()?);
            assert_eq!(fx.take_requests(), to_strings(&[genesis, block_hash]));
            let swap = fx.swap(SWAP_ID)?;
            assert_eq!(swap.state, SwapState::Pending);
            assert_eq!(swap.l2_claimer_address, None);
        }
        Ok(())
    }

    #[test]
    fn finds_the_payment_of_the_reserver() -> anyhow::Result<()> {
        const OTHER: Address = Address([3; 20]);
        for is_reserved_first in [true, false] {
            let mut fx = Fixture::new()?;
            let genesis =
                fx.connect_l1_blocks(bitcoin::BlockHash::all_zeros(), 1, 1)?[0];
            drop(fx.connect_l2_block(genesis)?);
            fx.create_swap(SWAP_ID, None)?;
            if is_reserved_first {
                fx.reserve_swap(SWAP_ID)?;
            }
            let paid_by_other =
                fx.connect_l1_block(genesis, swap_payment_by(SWAP_ID, OTHER)?)?;
            drop(fx.connect_l2_block(paid_by_other)?);
            assert!(!fx.search_next()?);
            let swap = fx.swap(SWAP_ID)?;
            if is_reserved_first {
                assert_eq!(swap.state, SwapState::Pending);
                assert_eq!(swap.l2_claimer_address, None);
            } else {
                assert_eq!(swap.state, SwapState::WaitingConfirmations(1, 2));
                assert_eq!(swap.l2_claimer_address, Some(OTHER));
                fx.reserve_swap(SWAP_ID)?;
            }

            let tx = swap_payment(SWAP_ID)?;
            let paid = fx.connect_l1_block(paid_by_other, tx.clone())?;
            drop(fx.connect_l2_block(paid)?);
            assert!(!fx.search_next()?);
            let swap = fx.swap(SWAP_ID)?;
            assert_eq!(swap.state, SwapState::WaitingConfirmations(1, 2));
            assert_eq!(swap.l1_txid.to_hex(), tx.compute_txid().to_string());
            assert_eq!(swap.l2_claimer_address, Some(CLAIMER));
        }
        Ok(())
    }

    #[test]
    fn reads_each_block_one_time() -> anyhow::Result<()> {
        let mut fx = Fixture::new()?;
        let blocks =
            fx.connect_l1_blocks(bitcoin::BlockHash::all_zeros(), 15, 1)?;
        drop(fx.connect_l2_block(blocks[2])?);
        assert!(!fx.search_next()?);
        assert_eq!(fx.take_requests(), Vec::<String>::new());

        fx.create_swap(SWAP_ID, None)?;
        drop(fx.connect_l2_block(blocks[14])?);
        assert!(fx.search_next()?);
        assert!(!fx.search_next()?);
        assert_eq!(fx.take_requests(), to_strings(&blocks[2..]));
        assert!(!fx.search_next()?);
        assert_eq!(fx.take_requests(), Vec::<String>::new());

        // The payment can be in the L1 block below the one that commits to the
        // sidechain block of a new swap
        let swap_id = SwapId([9; 32]);
        fx.create_swap(swap_id, None)?;
        let paid = fx.connect_l1_block(blocks[14], swap_payment(swap_id)?)?;
        drop(fx.connect_l2_block(paid)?);
        assert!(!fx.search_next()?);
        assert_eq!(fx.take_requests(), to_strings(&[blocks[14], paid]));
        assert_eq!(
            fx.swap(swap_id)?.state,
            SwapState::WaitingConfirmations(1, 2)
        );
        assert_eq!(fx.swap(SWAP_ID)?.state, SwapState::Pending);
        Ok(())
    }

    #[test]
    fn continues_after_an_l1_node_error() -> anyhow::Result<()> {
        let mut fx = Fixture::new()?;
        let genesis =
            fx.connect_l1_blocks(bitcoin::BlockHash::all_zeros(), 1, 1)?[0];
        drop(fx.connect_l2_block(genesis)?);
        fx.create_swap(SWAP_ID, None)?;
        let paid = fx.connect_l1_block(genesis, swap_payment(SWAP_ID)?)?;
        let tip = fx.connect_l1_blocks(paid, 1, 1)?[0];
        drop(fx.connect_l2_block(tip)?);

        let block = fx.l1_node.lock().blocks.remove(&paid.to_string());
        assert!(!fx.search_next()?);
        assert_eq!(fx.take_requests(), to_strings(&[genesis, paid]));
        assert_eq!(fx.swap(SWAP_ID)?.state, SwapState::Pending);

        fx.l1_node
            .lock()
            .blocks
            .extend(block.map(|block| (paid.to_string(), block)));
        assert!(!fx.search_next()?);
        assert_eq!(fx.take_requests(), to_strings(&[paid, tip]));
        assert_eq!(fx.swap(SWAP_ID)?.state, SwapState::ReadyToClaim);
        Ok(())
    }

    #[test]
    fn finds_a_payment_after_an_l1_reorg() -> anyhow::Result<()> {
        let mut fx = Fixture::new()?;
        let genesis =
            fx.connect_l1_blocks(bitcoin::BlockHash::all_zeros(), 1, 1)?[0];
        drop(fx.connect_l2_block(genesis)?);
        fx.create_swap(SWAP_ID, None)?;
        let stale = fx.connect_l1_blocks(genesis, 2, 1)?;
        let stale_header = fx.connect_l2_block(stale[1])?;
        assert!(!fx.search_next()?);
        assert_eq!(
            fx.take_requests(),
            to_strings(&[genesis, stale[0], stale[1]])
        );

        let mut rwtxn = fx.env.write_txn()?;
        let () = fx.state.disconnect_tip_header(&mut rwtxn, &stale_header)?;
        rwtxn.commit()?;
        let paid = fx.connect_l1_block(genesis, swap_payment(SWAP_ID)?)?;
        let tip = fx.connect_l1_blocks(paid, 1, 2)?[0];
        drop(fx.connect_l2_block(tip)?);
        assert!(!fx.search_next()?);
        assert_eq!(fx.take_requests(), to_strings(&[paid, tip]));
        assert_eq!(fx.swap(SWAP_ID)?.state, SwapState::ReadyToClaim);
        Ok(())
    }
}
