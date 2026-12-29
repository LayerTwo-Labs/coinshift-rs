//! RPC API

/// Exported for convenience
pub use typewit;

pub mod logger;
mod schema;

pub mod open_api {
    use jsonrpsee::{core::RpcResult, proc_macros::rpc};
    use l2l_openapi::open_api;

    use crate::schema;

    #[open_api]
    #[rpc(client, server)]
    pub trait Rpc {
        /// Get OpenAPI schema
        #[open_api_method(output_schema(PartialSchema = "schema::OpenApi"))]
        #[method(name = "openapi_schema")]
        async fn openapi_schema(&self) -> RpcResult<utoipa::openapi::OpenApi>;
    }
}

pub mod node {
    use std::collections::HashSet;

    use coinshift_types::{
        Address, Authorization, Authorized, Block, BlockHash, BlockIndex,
        BlockIndexOutput, BlockIndexSpend, BlockIndexTx, Body, Header, InPoint,
        M6id, MempoolTx, MerkleRoot, OutPoint, Output, OutputContent,
        PointedOutput, SpentOutput, SwapId, SwapReservation, Transaction,
        TxData, Txid, WithdrawalBundle, WithdrawalBundleStatus,
        net::{Peer, PeerAddress, PeerConnectionStatus},
        state::WithdrawalBundleInfo,
    };
    use jsonrpsee::{core::RpcResult, proc_macros::rpc};
    use l2l_openapi::open_api;
    use serde::{Deserialize, Serialize};
    use typewit::const_marker::Bool;
    use utoipa::ToSchema;

    use crate::{open_api, schema};

    #[open_api]
    #[rpc(client, server, server_bounds(Self: open_api::RpcServer))]
    pub trait PrivateRpc {
        /// Connect to a peer
        #[method(name = "connect_peer")]
        async fn connect_peer(&self, addr: PeerAddress) -> RpcResult<()>;

        /// Delete peer from known_peers DB.
        /// Connections to the peer are not terminated.
        #[method(name = "forget_peer")]
        async fn forget_peer(&self, addr: PeerAddress) -> RpcResult<()>;

        /// Invalidate a block, potentially re-orging to a valid ancestor of
        /// the current tip.
        #[method(name = "invalidate_block")]
        async fn invalidate_block(
            &self,
            block_hash: BlockHash,
        ) -> RpcResult<()>;

        /// Remove a tx from the mempool
        #[method(name = "remove_from_mempool")]
        async fn remove_from_mempool(&self, txid: Txid) -> RpcResult<()>;

        /// Stop the node
        #[method(name = "stop")]
        async fn stop(&self);
    }

    #[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
    pub struct TransactionVerbose {
        #[serde(flatten)]
        pub tx: Transaction,
        #[serde(with = "const_hex")]
        pub canonical_bytes: Vec<u8>,
    }

    pub mod get_block {
        use coinshift_types::{Authorization, Coinbase, Header};
        use jsonrpsee::{core::RpcResult, proc_macros::rpc};
        use serde::{Deserialize, Serialize, de::DeserializeOwned};
        use utoipa::ToSchema;

        use crate::node::TransactionVerbose;

        #[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
        pub struct BodyVerbose {
            pub coinbase: Coinbase,
            pub transactions: Vec<TransactionVerbose>,
            pub authorizations: Vec<Authorization>,
        }

        #[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
        pub struct BlockVerbose {
            pub header: Header,
            pub body: BodyVerbose,
        }

        pub mod verbosity {
            use coinshift_types::Block;
            use serde::{Serialize, de::DeserializeOwned};
            use typewit::const_marker::Bool;

            use crate::node::get_block::BlockVerbose;

            mod private {
                pub trait Sealed {}
            }

            pub trait Verbosity: Serialize + private::Sealed {
                type Response: DeserializeOwned + Serialize;
            }

            impl<const B: bool> private::Sealed for Bool<B> {}

            impl Verbosity for Bool<true> {
                type Response = BlockVerbose;
            }

            impl Verbosity for Bool<false> {
                type Response = Block;
            }

            impl private::Sealed for Option<Bool<false>> {}

            impl Verbosity for Option<Bool<false>> {
                type Response = <Bool<false> as Verbosity>::Response;
            }
        }
        pub use verbosity::Verbosity;

        #[rpc(client, server, server_bounds(
            V: DeserializeOwned + Verbosity,
            <V as Verbosity>::Response: Clone + 'static,
        ))]
        pub trait Rpc<V>
        where
            V: Verbosity,
        {
            /// Get the block with specified block hash, if it exists
            #[method(name = "get_block")]
            async fn get_block(
                &self,
                block_hash: coinshift_types::BlockHash,
                verbose: V,
            ) -> RpcResult<Option<V::Response>>;
        }

        pub mod untyped {
            use coinshift_types::{
                Address, Authorization, Block, BlockHash, Body, Coinbase,
                CoinbaseTxid, Header, M6id, MerkleRoot, Output, OutputContent,
                Transaction, TxData, Txid, transaction::Outputs,
            };
            use jsonrpsee::{
                core::{RpcResult, async_trait},
                proc_macros::rpc,
            };
            use l2l_openapi::open_api;
            use serde::Serialize;
            use typewit::const_marker::Bool;
            use utoipa::ToSchema;

            use crate::{
                node::{
                    TransactionVerbose,
                    get_block::{
                        BlockVerbose, BodyVerbose, RpcServer as GetBlock,
                    },
                },
                schema,
            };

            mod private {
                pub trait Sealed {}
            }

            impl<S> private::Sealed for S where
                S: GetBlock<Bool<false>> + GetBlock<Bool<true>>
            {
            }

            #[derive(Clone, Serialize, ToSchema)]
            #[serde(untagged)]
            pub enum Response {
                NonVerbose(Block),
                Verbose(BlockVerbose),
            }

            /// This trait exists only as a bound, and should not be implemented
            /// manually
            #[open_api(ref_schemas[
                Address, Authorization, Block, BlockHash, BlockVerbose, Body,
                BodyVerbose, Coinbase, CoinbaseTxid, Header, M6id, MerkleRoot,
                Output, OutputContent, Outputs, Transaction,
                TransactionVerbose, TxData, Txid, schema::BitcoinAddr,
                schema::BitcoinBlockHash, schema::BitcoinOutPoint,
                schema::UtreexoNodeHash, schema::UtreexoProof,
            ])]
            #[rpc(server, server_bounds(Self: private::Sealed))]
            pub trait Rpc {
                /// Get the block with specified block hash, if it exists
                #[method(name = "get_block")]
                async fn get_block(
                    &self,
                    block_hash: coinshift_types::BlockHash,
                    verbose: Option<bool>,
                ) -> RpcResult<Option<Response>>;
            }

            #[async_trait]
            impl<S> RpcServer for S
            where
                S: GetBlock<Bool<false>> + GetBlock<Bool<true>>,
            {
                async fn get_block(
                    &self,
                    block_hash: coinshift_types::BlockHash,
                    verbose: Option<bool>,
                ) -> RpcResult<Option<Response>> {
                    match verbose {
                        Some(true) => {
                            <Self as GetBlock<Bool<true>>>::get_block(
                                self,
                                block_hash,
                                Bool::<true>,
                            )
                            .await
                            .map(|res| res.map(Response::Verbose))
                        }
                        Some(false) | None => {
                            <Self as GetBlock<Bool<false>>>::get_block(
                                self,
                                block_hash,
                                Bool::<false>,
                            )
                            .await
                            .map(|res| res.map(Response::NonVerbose))
                        }
                    }
                }
            }
        }
        pub use untyped::RpcDoc;
    }

    #[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
    pub struct GetTransactionResponse {
        pub tx: Transaction,
        /// Block hash, if in the active chain
        pub block_hash: Option<BlockHash>,
    }

    #[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
    pub struct GetWithdrawalBundleResponse {
        pub info: WithdrawalBundleInfo,
        pub status: WithdrawalBundleStatus,
    }

    #[open_api(
        merge_apis[get_block::RpcDoc],
        ref_schemas[
            Address, Authorization, BlockHash, BlockIndexOutput,
            BlockIndexSpend, BlockIndexTx, Body, Header, InPoint, M6id,
            MerkleRoot, OutPoint, Output, OutputContent, PeerConnectionStatus,
            SpentOutput, Transaction, TxData, Txid, WithdrawalBundle,
            WithdrawalBundleInfo, WithdrawalBundleStatus, schema::BitcoinAddr,
            schema::BitcoinBlockHash, schema::BitcoinOutPoint,
            schema::BitcoinTransaction, schema::SocketAddr,
            schema::UtreexoNodeHash, schema::UtreexoProof,
        ],
    )]
    #[rpc(
        client,
        client_bounds(
            Self:
                get_block::RpcClient<Bool<false>>
                + get_block::RpcClient<Bool<true>>
        ),
        server,
        server_bounds(
            Self: open_api::RpcServer + get_block::untyped::RpcServer,
        ),
    )]
    pub trait Rpc {
        /// Connect a block template for which a BMM request was included in the
        /// specified mainchain block. Returns `true` if it was accepted as the new
        /// tip.
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "connect_block")]
        async fn connect_block(
            &self,
            block: Block,
            #[open_api_method_arg(schema(
                PartialSchema = "schema::BitcoinBlockHash"
            ))]
            main_block_hash: bitcoin::BlockHash,
        ) -> RpcResult<bool>;

        /// Get the block hash at the specified height in the active chain,
        /// if it exists
        #[open_api_method(output_schema(
            PartialSchema = "schema::Optional<coinshift_types::BlockHash>"
        ))]
        #[method(name = "get_block_hash")]
        async fn get_block_hash(
            &self,
            height: u32,
        ) -> RpcResult<Option<coinshift_types::BlockHash>>;

        /// Get the txids, sizes and encodings of the transactions of a block
        /// in the active chain, with the outputs that the block created or
        /// spent outside its body
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "get_block_index")]
        async fn get_block_index(
            &self,
            block_hash: coinshift_types::BlockHash,
        ) -> RpcResult<BlockIndex>;

        /// Get mainchain blocks that commit to a specified block hash
        #[open_api_method(output_schema(
            PartialSchema = "schema::BitcoinBlockHash"
        ))]
        #[method(name = "get_bmm_inclusions")]
        async fn get_bmm_inclusions(
            &self,
            block_hash: coinshift_types::BlockHash,
        ) -> RpcResult<Vec<bitcoin::BlockHash>>;

        /// Get the best mainchain block hash known by Coinshift
        #[open_api_method(output_schema(
            PartialSchema = "schema::Optional<schema::BitcoinBlockHash>"
        ))]
        #[method(name = "get_best_mainchain_block_hash")]
        async fn get_best_mainchain_block_hash(
            &self,
        ) -> RpcResult<Option<bitcoin::BlockHash>>;

        /// Get the best sidechain block hash known by Coinshift
        #[open_api_method(output_schema(
            PartialSchema = "schema::Optional<coinshift_types::BlockHash>"
        ))]
        #[method(name = "get_best_sidechain_block_hash")]
        async fn get_best_sidechain_block_hash(
            &self,
        ) -> RpcResult<Option<coinshift_types::BlockHash>>;

        /// Get stxos for addresses
        #[method(name = "get_stxos")]
        async fn get_stxos(
            &self,
            addresses: HashSet<Address>,
        ) -> RpcResult<Vec<PointedOutput<SpentOutput>>>;

        /// Get the on-chain reservation of a swap, if any. A reservation
        /// lapses `accept_expiration_blocks` after `accepted_at_height`.
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "get_swap_reservation")]
        async fn get_swap_reservation(
            &self,
            swap_id: SwapId,
        ) -> RpcResult<Option<SwapReservation>>;

        /// Get transaction by txid
        #[method(name = "get_transaction")]
        async fn get_transaction(
            &self,
            txid: Txid,
        ) -> RpcResult<Option<GetTransactionResponse>>;

        /// Get utxos for addresses
        #[method(name = "get_utxos")]
        async fn get_utxos(
            &self,
            addresses: HashSet<Address>,
        ) -> RpcResult<Vec<PointedOutput>>;

        /// Get withdrawal bundle by M6id
        #[method(name = "get_withdrawal_bundle")]
        async fn get_withdrawal_bundle(
            &self,
            m6id: M6id,
        ) -> RpcResult<Option<GetWithdrawalBundleResponse>>;

        /// Get the current block count
        #[method(name = "getblockcount")]
        async fn getblockcount(&self) -> RpcResult<u32>;

        /// Get the height of the latest failed withdrawal bundle
        #[method(name = "latest_failed_withdrawal_bundle_height")]
        async fn latest_failed_withdrawal_bundle_height(
            &self,
        ) -> RpcResult<Option<u32>>;

        /// List the transactions that the mempool holds, in no particular
        /// order
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "list_mempool")]
        async fn list_mempool(&self) -> RpcResult<Vec<MempoolTx>>;

        /// List peers
        #[method(name = "list_peers")]
        async fn list_peers(&self) -> RpcResult<Vec<Peer>>;

        /// List all UTXOs
        #[method(name = "list_utxos")]
        async fn list_utxos(&self) -> RpcResult<Vec<PointedOutput>>;

        /// Get pending withdrawal bundle
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "pending_withdrawal_bundle")]
        async fn pending_withdrawal_bundle(
            &self,
        ) -> RpcResult<Option<WithdrawalBundle>>;

        /// Get total sidechain wealth
        #[method(name = "sidechain_wealth")]
        async fn sidechain_wealth_sats(&self) -> RpcResult<u64>;

        /// Verify and broadcast a transaction
        #[method(name = "submit_transaction")]
        async fn submit_transaction(
            &self,
            transaction: Authorized<Transaction>,
        ) -> RpcResult<Txid>;
    }
}

pub mod events {
    use coinshift_types::NodeEvent;
    use jsonrpsee::{core::SubscriptionResult, proc_macros::rpc};

    #[rpc(client, server)]
    pub trait Rpc {
        /// Subscribe to tip and mempool changes. The node closes the
        /// subscription with an error if the subscriber falls behind.
        #[subscription(
            name = "subscribe_events",
            unsubscribe = "unsubscribe_events",
            item = NodeEvent
        )]
        async fn subscribe_events(&self) -> SubscriptionResult;
    }
}

pub mod wallet {
    use coinshift_types::{
        Address, Authorization, Authorized, Block, BlockHash, Body, Coinbase,
        CoinbaseTxid, Header, M6id, MerkleRoot, OutPoint, Output,
        OutputContent, PointedOutput, Transaction, TxData, Txid,
        transaction::Outputs,
        wallet::{Balance, TransferDests},
    };
    use jsonrpsee::{core::RpcResult, proc_macros::rpc};
    use l2l_openapi::open_api;
    use serde::{Deserialize, Serialize};
    use utoipa::ToSchema;

    use crate::{open_api, schema};

    #[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
    pub struct GetBlockTemplateResponse {
        /// Block hash to commit to in a BMM request
        pub critical_hash: BlockHash,
        /// Block to pass to `connect_block` once its BMM request is included in a
        /// mainchain block
        pub block: Block,
        /// Fees collected by the transactions in the block, in sats
        pub fees_sats: u64,
    }

    #[open_api(ref_schemas[
        Address, Authorization, Block, BlockHash, Body, Coinbase, CoinbaseTxid,
        Header, M6id, MerkleRoot, OutPoint, Output, OutputContent, Outputs,
        Transaction, TxData, Txid, schema::BitcoinAddr, schema::BitcoinBlockHash,
        schema::BitcoinOutPoint, schema::UtreexoNodeHash, schema::UtreexoProof,
    ])]
    #[rpc(client, server, server_bounds(Self: open_api::RpcServer))]
    pub trait Rpc {
        /// Get balance in sats
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "balance")]
        async fn balance(&self) -> RpcResult<Balance>;

        /// Deposit to address
        #[open_api_method(output_schema(
            PartialSchema = "schema::BitcoinTxid"
        ))]
        #[method(name = "create_deposit")]
        async fn create_deposit(
            &self,
            address: Address,
            value_sats: u64,
            fee_sats: u64,
        ) -> RpcResult<bitcoin::Txid>;

        /// Create a tx that transfers funds to the specified address
        #[method(name = "create_transfer")]
        async fn create_transfer(
            &self,
            dest: Address,
            value_sats: u64,
            fee_sats: u64,
        ) -> RpcResult<Txid>;

        /// Create a tx that transfers funds to each address in `dests`,
        /// which maps an address to a value in sats.
        #[method(name = "create_transfer_many")]
        async fn create_transfer_many(
            &self,
            dests: TransferDests,
            fee_sats: u64,
        ) -> RpcResult<Txid>;

        /// Creates a tx that initiates a withdrawal to the specified mainchain
        /// address
        #[method(name = "create_withdrawal")]
        async fn create_withdrawal(
            &self,
            #[open_api_method_arg(schema(
                PartialSchema = "schema::BitcoinAddr"
            ))]
            mainchain_address: bitcoin::Address<
                bitcoin::address::NetworkUnchecked,
            >,
            amount_sats: u64,
            fee_sats: u64,
            mainchain_fee_sats: u64,
        ) -> RpcResult<Txid>;

        /// Format a deposit address
        #[method(name = "format_deposit_address")]
        async fn format_deposit_address(
            &self,
            address: Address,
        ) -> RpcResult<String>;

        /// Generate a mnemonic seed phrase
        #[method(name = "generate_mnemonic")]
        async fn generate_mnemonic(&self) -> RpcResult<String>;

        /// Assemble a block to blind merge mine, without requesting BMM for it.
        /// The caller requests BMM for `critical_hash` itself, then passes the
        /// block back to `connect_block`.
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "get_block_template")]
        async fn get_block_template(
            &self,
        ) -> RpcResult<GetBlockTemplateResponse>;

        /// Get a new address
        #[method(name = "get_new_address")]
        async fn get_new_address(&self) -> RpcResult<Address>;

        /// Get the issued wallet addresses, sorted by base58 encoding
        #[method(name = "get_wallet_addresses")]
        async fn get_wallet_addresses(&self) -> RpcResult<Vec<Address>>;

        /// Get wallet UTXOs
        #[method(name = "get_wallet_utxos")]
        async fn get_wallet_utxos(&self) -> RpcResult<Vec<PointedOutput>>;

        /// Get the unconfirmed wallet UTXOs that the wallet may spend. The
        /// `--spend-unconfirmed` option decides which ones qualify.
        #[method(name = "get_unconfirmed_wallet_utxos")]
        async fn get_unconfirmed_wallet_utxos(
            &self,
        ) -> RpcResult<Vec<PointedOutput>>;

        /// Attempt to mine a sidechain block
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "mine")]
        async fn mine(&self, fee: Option<u64>) -> RpcResult<()>;

        /// Set the wallet seed from a mnemonic seed phrase and an optional
        /// BIP39 passphrase
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "set_seed_from_mnemonic")]
        async fn set_seed_from_mnemonic(
            &self,
            mnemonic: String,
            passphrase: Option<String>,
        ) -> RpcResult<()>;

        /// Sign a transaction, and optionally broadcast it.
        #[method(name = "sign_transaction")]
        async fn sign_transaction(
            &self,
            transaction: Transaction,
            broadcast: Option<bool>,
        ) -> RpcResult<Authorized<Transaction>>;
    }
}

// `create_swap` takes 7 positional params; the RPC macro copies them.
#[allow(clippy::too_many_arguments)]
pub mod coinshift {
    use coinshift_types::{
        Address, BlockHash, MainchainSyncPhase, MainchainSyncProgress,
        ParentChainType, Swap, SwapDirection, SwapId, SwapState, SwapTxId,
        Txid,
    };
    use jsonrpsee::{core::RpcResult, proc_macros::rpc};
    use l2l_openapi::open_api;

    use crate::{open_api, schema};

    #[open_api(ref_schemas[
        Address, BlockHash, MainchainSyncPhase, ParentChainType, SwapDirection,
        SwapId, SwapState, SwapTxId,
    ])]
    #[rpc(client, server, server_bounds(Self: open_api::RpcServer))]
    pub trait Rpc {
        /// Accept an open swap for a claimer, before the L1 payment.
        /// The reservation is on chain, so every node agrees who can claim.
        /// `l2_claimer_address` defaults to an address of this wallet.
        #[method(name = "accept_swap")]
        async fn accept_swap(
            &self,
            swap_id: SwapId,
            l2_claimer_address: Option<Address>,
            fee_sats: Option<u64>,
        ) -> RpcResult<Txid>;

        /// Cancel an open swap that nobody reserved, on chain. The escrow,
        /// less the fee, goes back to this wallet.
        #[method(name = "cancel_swap")]
        async fn cancel_swap(
            &self,
            swap_id: SwapId,
            fee_sats: Option<u64>,
        ) -> RpcResult<Txid>;

        /// Claim a swap after its L1 transaction has the required
        /// confirmations. The escrow goes to the L2 address that the L1
        /// transaction commits to; `l2_claimer_address` must be that address.
        /// `l1_proof` is a hex-encoded borsh `L1PaymentProof`. By default, the
        /// configured L1 node gives the proof.
        #[method(name = "claim_swap")]
        async fn claim_swap(
            &self,
            swap_id: SwapId,
            l2_claimer_address: Option<Address>,
            l1_proof: Option<String>,
        ) -> RpcResult<Txid>;

        /// Create an L2 to L1 swap. With no `l2_recipient`, anyone can fill
        /// the swap.
        #[open_api_method(output_schema(
            PartialSchema = "schema::Tuple<SwapId, Txid>"
        ))]
        #[method(name = "create_swap")]
        async fn create_swap(
            &self,
            parent_chain: ParentChainType,
            l1_recipient_address: String,
            l1_amount_sats: u64,
            l2_recipient: Option<Address>,
            l2_amount_sats: u64,
            required_confirmations: Option<u32>,
            fee_sats: u64,
        ) -> RpcResult<(SwapId, Txid)>;

        /// Get swap status
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "get_swap_status")]
        async fn get_swap_status(
            &self,
            swap_id: SwapId,
        ) -> RpcResult<Option<Swap>>;

        /// Get the hex-encoded data of the `OP_RETURN` output that the L1
        /// payment must have. It commits the payment to the swap and to
        /// the L2 address that gets the escrow.
        #[method(name = "l1_payment_commitment")]
        async fn l1_payment_commitment(
            &self,
            swap_id: SwapId,
            l2_claimer_address: Address,
        ) -> RpcResult<String>;

        /// List all swaps
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "list_swaps")]
        async fn list_swaps(&self) -> RpcResult<Vec<Swap>>;

        /// List swaps for a recipient
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "list_swaps_by_recipient")]
        async fn list_swaps_by_recipient(
            &self,
            recipient: Address,
        ) -> RpcResult<Vec<Swap>>;

        /// Get the progress of the startup sync with the mainchain
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "mainchain_sync_progress")]
        async fn mainchain_sync_progress(
            &self,
        ) -> RpcResult<MainchainSyncProgress>;

        /// Rebuild all swaps from the blockchain, and return the number of
        /// swaps
        #[method(name = "reconstruct_swaps")]
        async fn reconstruct_swaps(&self) -> RpcResult<u32>;

        /// Set the L1 txid of a swap. `claim_swap` gets the L1 payment proof
        /// for this txid.
        #[method(name = "update_swap_l1_txid")]
        async fn update_swap_l1_txid(
            &self,
            swap_id: SwapId,
            l1_txid_hex: String,
            confirmations: u32,
            l2_claimer_address: Option<Address>,
        ) -> RpcResult<()>;
    }
}

#[cfg(test)]
mod test;
