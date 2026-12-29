//! Parent Chain RPC client for querying L1 blockchain transactions
//!
//! This module provides a generic RPC client that works with any Bitcoin-compatible
//! blockchain (Bitcoin, Bitcoin Cash, Litecoin, etc.) that implements the standard
//! Bitcoin Core JSON-RPC interface.

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{path::Path, time::Duration};
use thiserror::Error;

use crate::{
    state::l1_proof::{self, L1PaymentProof},
    types::{Address, ParentChainType, SwapId},
};

/// Convert a Bitcoin Core-style RPC `vout.value` (BTC as `f64`) to satoshis.
///
/// Bitcoin Core JSON-RPC returns amounts as floats. Multiplying by 1e8 and
/// casting with `as u64` **truncates**, so values that are not exact in binary
/// floating point (for example `0.29`) become one sat too low and never match
/// an exact sat target. This helper **rounds** to the nearest sat instead.
///
/// Returns `None` for non-finite, negative, or out-of-range values.
pub fn btc_rpc_value_to_sats(value: f64) -> Option<u64> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let sats = (value * 100_000_000.0).round();
    if sats < 0.0 || sats > u64::MAX as f64 {
        return None;
    }
    Some(sats as u64)
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("HTTP request error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Invalid hex in response")]
    Hex(#[from] const_hex::FromHexError),
    #[error("JSON parsing error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("RPC error: {0}")]
    Rpc(String),
    #[error("Invalid response format")]
    InvalidResponse,
    #[error("Transaction not found")]
    TransactionNotFound,
    /// Node's chain type does not match expected (e.g. expected Signet, got main)
    #[error(
        "Node chain mismatch: expected {expected:?}, node reported chain \"{chain}\""
    )]
    ChainMismatch {
        expected: ParentChainType,
        chain: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcConfig {
    pub url: String,
    pub user: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RpcResponse<T> {
    result: Option<T>,
    error: Option<RpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RpcError {
    code: i32,
    message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionInfo {
    pub txid: String,
    pub confirmations: u32,
    pub blockheight: Option<u32>,
    pub vout: Vec<Vout>,
    pub vin: Vec<Vin>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vout {
    pub value: f64,
    #[serde(rename = "scriptPubKey")]
    pub script_pub_key: ScriptPubKey,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptPubKey {
    pub address: Option<String>,
    pub addresses: Option<Vec<String>>,
    pub hex: Option<String>,
}

impl TransactionInfo {
    /// Swap and L2 claimer that the transaction commits to
    pub fn swap_commitment(&self) -> Option<(SwapId, Address)> {
        self.vout.iter().find_map(|vout| {
            let script_bytes =
                const_hex::decode(vout.script_pub_key.hex.as_ref()?).ok()?;
            l1_proof::parse_commitment(bitcoin::Script::from_bytes(
                &script_bytes,
            ))
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vin {
    pub txid: Option<String>,
    pub vout: Option<u32>,
}

/// RPC client for communicating with parent chain nodes (Bitcoin, Bitcoin Cash, Litecoin, etc.)
///
/// This client uses the standard Bitcoin Core JSON-RPC interface, which is compatible
/// with most Bitcoin-derivative blockchains.
pub struct ParentChainRpcClient {
    config: RpcConfig,
    client: reqwest::blocking::Client,
}

impl ParentChainRpcClient {
    pub fn new(config: RpcConfig) -> Self {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("Failed to create HTTP client");

        Self { config, client }
    }

    pub(crate) fn call<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<T, Error> {
        // Use jsonrpc "1.0" for compatibility with nodes that accept curl-style requests (e.g. BCH)
        let request = json!({
            "jsonrpc": "1.0",
            "id": "coinshift",
            "method": method,
            "params": params
        });

        tracing::debug!(
            url = %self.config.url,
            method = %method,
            params = %serde_json::to_string(&params).unwrap_or_else(|_| "invalid json".to_string()),
            "Making RPC call"
        );

        let mut request_builder =
            self.client.post(&self.config.url).json(&request);

        if !self.config.user.is_empty() {
            request_builder = request_builder
                .basic_auth(&self.config.user, Some(&self.config.password));
        }

        let response = match request_builder.send() {
            Ok(resp) => resp,
            Err(e) => {
                tracing::error!(
                    url = %self.config.url,
                    method = %method,
                    error = %e,
                    "Failed to send RPC request"
                );
                return Err(Error::Http(e));
            }
        };

        let status = response.status();
        tracing::debug!(
            url = %self.config.url,
            method = %method,
            status = %status,
            "Received RPC response"
        );

        // Get response headers
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("unknown");
        tracing::debug!(
            url = %self.config.url,
            method = %method,
            content_type = %content_type,
            "Response headers"
        );

        // Read the raw response body for debugging
        let response_text = match response.text() {
            Ok(text) => text,
            Err(e) => {
                tracing::error!(
                    url = %self.config.url,
                    method = %method,
                    status = %status,
                    error = %e,
                    "Failed to read response body as text"
                );
                return Err(Error::Http(e));
            }
        };

        tracing::debug!(
            url = %self.config.url,
            method = %method,
            status = %status,
            response_body = %response_text,
            "Raw RPC response body"
        );

        // Try to parse as JSON
        let json: RpcResponse<T> = match serde_json::from_str(&response_text) {
            Ok(parsed) => parsed,
            Err(e) => {
                tracing::error!(
                    url = %self.config.url,
                    method = %method,
                    status = %status,
                    response_body = %response_text,
                    error = %e,
                    "Failed to parse response as JSON"
                );
                return Err(Error::Json(e));
            }
        };

        if let Some(error) = json.error {
            tracing::error!(
                url = %self.config.url,
                method = %method,
                rpc_error_code = %error.code,
                rpc_error_message = %error.message,
                "RPC returned error"
            );
            return Err(Error::Rpc(format!(
                "{}: {}",
                error.code, error.message
            )));
        }

        json.result.ok_or(Error::InvalidResponse)
    }

    /// Get transaction by ID
    pub fn get_transaction(
        &self,
        txid: &str,
    ) -> Result<TransactionInfo, Error> {
        tracing::debug!(
            txid = %txid,
            "Fetching transaction from RPC"
        );
        let result = self
            .call::<TransactionInfo>("getrawtransaction", json!([txid, true]));
        match &result {
            Ok(tx_info) => {
                tracing::debug!(
                    txid = %txid,
                    confirmations = %tx_info.confirmations,
                    blockheight = ?tx_info.blockheight,
                    "Successfully fetched transaction"
                );
            }
            Err(e) => {
                tracing::error!(
                    txid = %txid,
                    error = %e,
                    error_debug = ?e,
                    "Failed to fetch transaction"
                );
            }
        }
        result
    }

    /// Get the proof of an L1 payment for a `SwapClaim`. The node needs
    /// `-txindex` if the outputs of the payment are spent.
    pub fn get_l1_payment_proof(
        &self,
        txid: &str,
    ) -> Result<L1PaymentProof, Error> {
        let merkle_block: String =
            self.call("gettxoutproof", json!([[txid]]))?;
        let raw_tx: String =
            self.call("getrawtransaction", json!([txid, false]))?;
        Ok(L1PaymentProof::new(
            const_hex::decode(merkle_block)?,
            const_hex::decode(raw_tx)?,
        ))
    }

    /// Get confirmations for a transaction by ID
    pub fn get_transaction_confirmations(
        &self,
        txid: &str,
    ) -> Result<u32, Error> {
        let tx = self.get_transaction(txid)?;
        Ok(tx.confirmations)
    }

    /// Get transactions for an address
    /// Returns list of transaction IDs
    pub fn list_transactions(
        &self,
        address: &str,
    ) -> Result<Vec<String>, Error> {
        // Use listunspent to find transactions (works for most cases)
        // For more comprehensive results, we'd need to use a block explorer API
        // or maintain our own index
        let unspent: Vec<serde_json::Value> =
            self.call("listunspent", json!([0, 999999, [address]]))?;

        let mut txids = std::collections::HashSet::new();
        for utxo in unspent {
            if let Some(txid) = utxo.get("txid").and_then(|v| v.as_str()) {
                txids.insert(txid.to_string());
            }
        }

        // Also try to get transactions from getreceivedbyaddress (if available)
        // This is a fallback, but not all nodes support it
        // Note: We don't use the result, but calling it may help populate the node's internal index
        let _result: Result<f64, _> =
            self.call("getreceivedbyaddress", json!([address, 0]));

        Ok(txids.into_iter().collect())
    }

    /// Get current block height
    pub fn get_block_height(&self) -> Result<u32, Error> {
        let info: serde_json::Value =
            self.call("getblockchaininfo", json!([]))?;
        let blocks = info
            .get("blocks")
            .and_then(|v| v.as_u64())
            .ok_or(Error::InvalidResponse)?;
        Ok(blocks as u32)
    }

    /// Get the chain name from getblockchaininfo (e.g. "signet", "main", "regtest").
    /// Used to detect the chain of the node.
    pub fn get_blockchain_chain_name(&self) -> Result<String, Error> {
        let info: serde_json::Value =
            self.call("getblockchaininfo", json!([]))?;
        let chain = info
            .get("chain")
            .and_then(|v| v.as_str())
            .ok_or(Error::InvalidResponse)?;
        Ok(chain.to_lowercase())
    }

    /// Find transactions to an address matching a specific amount.
    /// Returns (sender_address, tx_info).
    /// Only includes transactions that are in a block (blockheight is Some).
    pub fn find_transactions_by_address_and_amount(
        &self,
        address: &str,
        amount_sats: u64,
    ) -> Result<Vec<(String, TransactionInfo)>, Error> {
        // Get all transactions for this address
        let txids = self.list_transactions(address)?;
        let mut matches = Vec::new();
        let _current_height = self.get_block_height()?;

        for txid in txids {
            match self.get_transaction(&txid) {
                Ok(tx) => {
                    // Check if any output matches the address and amount
                    for vout in &tx.vout {
                        let Some(vout_value_sats) =
                            btc_rpc_value_to_sats(vout.value)
                        else {
                            continue;
                        };
                        let matches_address = vout
                            .script_pub_key
                            .address
                            .as_ref()
                            .map(|addr| addr == address)
                            .unwrap_or(false)
                            || vout
                                .script_pub_key
                                .addresses
                                .as_ref()
                                .map(|addrs| {
                                    addrs.contains(&address.to_string())
                                })
                                .unwrap_or(false);

                        if matches_address && vout_value_sats == amount_sats {
                            // Extract sender address from first input
                            let sender_address = if let Some(vin) =
                                tx.vin.first()
                            {
                                if let (Some(input_txid), Some(input_vout)) =
                                    (&vin.txid, &vin.vout)
                                {
                                    // Get the input transaction to find sender
                                    match self.get_transaction(input_txid) {
                                        Ok(input_tx) => {
                                            if let Some(input_vout_data) =
                                                input_tx
                                                    .vout
                                                    .get(*input_vout as usize)
                                            {
                                                input_vout_data
                                                    .script_pub_key
                                                    .address
                                                    .clone()
                                                    .or_else(|| {
                                                        input_vout_data
                                                            .script_pub_key
                                                            .addresses
                                                            .as_ref()
                                                            .and_then(|addrs| {
                                                                addrs
                                                                    .first()
                                                                    .cloned()
                                                            })
                                                    })
                                            } else {
                                                None
                                            }
                                        }
                                        Err(_) => None,
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            let sender = sender_address
                                .unwrap_or_else(|| "unknown".to_string());
                            matches.push((sender, tx));
                            break; // Found a match, no need to check other outputs
                        }
                    }
                }
                Err(Error::TransactionNotFound) => {
                    // Transaction might have been spent, skip it
                    continue;
                }
                Err(e) => {
                    tracing::warn!("Error getting transaction {}: {}", txid, e);
                    continue;
                }
            }
        }

        Ok(matches)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalRpcConfigFile {
    url: String,
    user: String,
    password: String,
}

/// Default L1 config of each parent chain: a node on this machine
pub fn default_l1_configs() -> Vec<(ParentChainType, RpcConfig)> {
    [
        ParentChainType::BTC,
        ParentChainType::Regtest,
        ParentChainType::Signet,
    ]
    .into_iter()
    .map(|parent_chain| {
        let rpc_config = RpcConfig {
            url: parent_chain.default_rpc_url_hint().to_owned(),
            user: "user".to_owned(),
            password: "password".to_owned(),
        };
        (parent_chain, rpc_config)
    })
    .collect()
}

/// Detect the chain of the node at the given config, with the "chain" field of
/// getblockchaininfo.
/// Returns the detected chain type and the raw "chain" string from the node.
pub fn detect_chain_type(
    config: &RpcConfig,
) -> Result<(ParentChainType, String), Error> {
    let client = ParentChainRpcClient::new(config.clone());
    let chain = client.get_blockchain_chain_name()?;
    let detected = match chain.as_str() {
        "main" => ParentChainType::BTC,
        "regtest" => ParentChainType::Regtest,
        "signet" => ParentChainType::Signet,
        _ => {
            return Err(Error::ChainMismatch {
                expected: ParentChainType::Signet, // arbitrary for this error
                chain: chain.clone(),
            });
        }
    };
    Ok((detected, chain))
}

/// Add the default config for each chain in `chains_to_enable` that has no
/// entry in the L1 config file. Creates the parent directory if needed.
pub fn write_l1_config_file(
    path: &Path,
    chains_to_enable: &[ParentChainType],
) -> std::io::Result<()> {
    let mut configs: std::collections::HashMap<
        ParentChainType,
        LocalRpcConfigFile,
    > = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    for (chain, rpc) in default_l1_configs() {
        if chains_to_enable.contains(&chain) {
            configs.entry(chain).or_insert(LocalRpcConfigFile {
                url: rpc.url,
                user: rpc.user,
                password: rpc.password,
            });
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(&configs)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, json)?;
    Ok(())
}

/// Validate the entry for `parent_chain` in the L1 config file: the node must
/// report the expected chain. Call before app start.
pub fn validate_l1_config_file(
    path: &Path,
    parent_chain: ParentChainType,
) -> Result<(), Error> {
    let file_content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return Ok(()), // no file or unreadable: no config to validate
    };
    let mut configs: std::collections::HashMap<
        ParentChainType,
        LocalRpcConfigFile,
    > = match serde_json::from_str(&file_content) {
        Ok(c) => c,
        Err(_) => return Ok(()), // invalid JSON: will be overwritten when user saves
    };
    if let Some(local) = configs.remove(&parent_chain) {
        let rpc = RpcConfig {
            url: local.url,
            user: local.user,
            password: local.password,
        };
        let (detected, chain_name) = detect_chain_type(&rpc)?;
        if detected != parent_chain {
            return Err(Error::ChainMismatch {
                expected: parent_chain,
                chain: chain_name,
            });
        }
    }
    Ok(())
}

/// Load RPC config for a parent chain from a JSON file.
///
/// The file format is `{ "<ParentChainType>": { "url": "...", "user": "...", "password": "..." }, ... }`
/// (e.g. the same format written by the GUI to `l1_rpc_configs.json`).
pub fn load_rpc_config_from_path(
    path: &Path,
    parent_chain: ParentChainType,
) -> Option<RpcConfig> {
    let file_content = std::fs::read_to_string(path).ok()?;
    let configs: std::collections::HashMap<
        ParentChainType,
        LocalRpcConfigFile,
    > = serde_json::from_str(&file_content).ok()?;
    let local = configs.get(&parent_chain)?;
    Some(RpcConfig {
        url: local.url.clone(),
        user: local.user.clone(),
        password: local.password.clone(),
    })
}

/// Get RPC config for a parent chain
/// This is a placeholder - in practice, this should access the GUI's stored config
pub fn get_rpc_config(_parent_chain: ParentChainType) -> Option<RpcConfig> {
    // TODO: Access stored RPC config from GUI/app state
    // For now, return None to indicate no config available
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Network;

    /// Truncating `as u64` after `* 1e8` is the bug this helper replaces.
    fn truncating_cast_sats(value: f64) -> u64 {
        (value * 100_000_000.0) as u64
    }

    #[test]
    fn btc_rpc_value_to_sats_rounds_classic_truncation_case() {
        // 0.29 is not exact in binary f64; truncation yields one sat short.
        assert_eq!(truncating_cast_sats(0.29), 28_999_999);
        assert_eq!(btc_rpc_value_to_sats(0.29), Some(29_000_000));
    }

    #[test]
    fn btc_rpc_value_to_sats_exact_and_whole_coins() {
        assert_eq!(btc_rpc_value_to_sats(1.0), Some(100_000_000));
        assert_eq!(btc_rpc_value_to_sats(0.0), Some(0));
        assert_eq!(btc_rpc_value_to_sats(0.00000001), Some(1));
        assert_eq!(btc_rpc_value_to_sats(50.0), Some(5_000_000_000));
    }

    #[test]
    fn btc_rpc_value_to_sats_rejects_invalid() {
        assert_eq!(btc_rpc_value_to_sats(f64::NAN), None);
        assert_eq!(btc_rpc_value_to_sats(f64::INFINITY), None);
        assert_eq!(btc_rpc_value_to_sats(f64::NEG_INFINITY), None);
        assert_eq!(btc_rpc_value_to_sats(-0.01), None);
    }

    #[test]
    fn btc_rpc_value_to_sats_matches_swap_target_where_cast_would_not() {
        // Automatic match and GUI claim both compare against exact sat targets.
        let target_sats = 29_000_000u64;
        let rpc_float = 0.29_f64;
        assert_ne!(
            truncating_cast_sats(rpc_float),
            target_sats,
            "precondition: cast must miss the target (documents the bug)"
        );
        assert_eq!(
            btc_rpc_value_to_sats(rpc_float),
            Some(target_sats),
            "rounded conversion must hit the exact sat target used by swaps"
        );
    }

    #[test]
    fn load_rpc_config_from_path_missing_file_returns_none() {
        let path = Path::new("/nonexistent/l1_rpc_configs.json");
        assert!(
            load_rpc_config_from_path(path, ParentChainType::Regtest).is_none()
        );
    }

    #[test]
    fn load_rpc_config_from_path_valid_file_returns_config() {
        let dir = std::env::temp_dir();
        let path = dir.join("coinshift_l1_rpc_test.json");
        let configs = serde_json::json!({
            "Regtest": { "url": "http://127.0.0.1:18443", "user": "u", "password": "p" }
        });
        std::fs::write(&path, configs.to_string()).unwrap();
        let cfg = load_rpc_config_from_path(&path, ParentChainType::Regtest);
        drop(std::fs::remove_file(&path)); // best-effort cleanup
        assert!(cfg.is_some());
        let cfg = cfg.unwrap();
        assert_eq!(cfg.url, "http://127.0.0.1:18443");
        assert_eq!(cfg.user, "u");
        assert_eq!(cfg.password, "p");
    }

    #[test]
    fn load_rpc_config_from_path_wrong_chain_returns_none() {
        let dir = std::env::temp_dir();
        let path = dir.join("coinshift_l1_rpc_test2.json");
        let configs = serde_json::json!({
            "Signet": { "url": "http://127.0.0.1:38332", "user": "u", "password": "p" }
        });
        std::fs::write(&path, configs.to_string()).unwrap();
        let cfg = load_rpc_config_from_path(&path, ParentChainType::Regtest);
        drop(std::fs::remove_file(&path)); // best-effort cleanup
        assert!(cfg.is_none());
    }

    #[test]
    fn each_network_has_a_default_l1_config() {
        for (network, url) in [
            (Network::Betanet, "http://localhost:8332"),
            (Network::Regtest, "http://localhost:18443"),
            (Network::Signet, "http://localhost:38332"),
        ] {
            let parent_chain = ParentChainType::for_network(network);
            let (_, rpc_config) = default_l1_configs()
                .into_iter()
                .find(|(chain, _)| *chain == parent_chain)
                .unwrap();
            assert_eq!(rpc_config.url, url);
        }
    }

    #[test]
    fn validate_l1_config_file_empty_or_missing_ok() {
        let path = Path::new("/nonexistent/l1_rpc_configs.json");
        assert!(validate_l1_config_file(path, ParentChainType::Signet).is_ok());
    }

    /// Serves `getblockchaininfo` for one request, and returns the URL and the
    /// `Authorization` header of that request.
    fn serve_chain_info(
        chain: &'static str,
    ) -> anyhow::Result<(String, std::thread::JoinHandle<Option<String>>)> {
        use std::io::{BufRead as _, Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader =
                std::io::BufReader::new(stream.try_clone().unwrap());
            let mut content_length = 0;
            let mut authorization = None;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let Some((name, value)) = line.trim_end().split_once(": ")
                else {
                    if line.trim_end().is_empty() {
                        break;
                    }
                    continue;
                };
                match name.to_ascii_lowercase().as_str() {
                    "authorization" => authorization = Some(value.to_owned()),
                    "content-length" => content_length = value.parse().unwrap(),
                    _ => (),
                }
            }
            reader.read_exact(&mut vec![0; content_length]).unwrap();
            let body = json!({ "result": { "chain": chain } }).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            authorization
        });
        Ok((url, server))
    }

    fn write_signet_config(path: &Path, url: &str) -> std::io::Result<()> {
        let configs = json!({
            "Signet": { "url": url, "user": "alice", "password": "secret" }
        });
        std::fs::write(path, configs.to_string())
    }

    #[test]
    fn validate_l1_config_file_accepts_a_custom_node() -> anyhow::Result<()> {
        let dir = temp_dir::TempDir::new()?;
        let path = dir.child("l1_rpc_configs.json");
        let (url, server) = serve_chain_info("signet")?;
        write_signet_config(&path, &url)?;
        validate_l1_config_file(&path, ParentChainType::Signet)?;
        // base64 of `alice:secret`
        assert_eq!(
            server.join().unwrap().as_deref(),
            Some("Basic YWxpY2U6c2VjcmV0")
        );
        Ok(())
    }

    #[test]
    fn validate_l1_config_file_refuses_another_chain() -> anyhow::Result<()> {
        let dir = temp_dir::TempDir::new()?;
        let path = dir.child("l1_rpc_configs.json");
        let (url, server) = serve_chain_info("main")?;
        write_signet_config(&path, &url)?;
        assert!(matches!(
            validate_l1_config_file(&path, ParentChainType::Signet),
            Err(Error::ChainMismatch { .. })
        ));
        server.join().unwrap();
        Ok(())
    }

    #[test]
    fn write_l1_config_file_keeps_a_custom_node() -> anyhow::Result<()> {
        let dir = temp_dir::TempDir::new()?;
        let path = dir.child("l1_rpc_configs.json");
        write_signet_config(&path, "http://node.example:38332")?;
        write_l1_config_file(
            &path,
            &[ParentChainType::Regtest, ParentChainType::Signet],
        )?;
        let url = |chain| {
            load_rpc_config_from_path(&path, chain).map(|config| config.url)
        };
        assert_eq!(
            url(ParentChainType::Signet).as_deref(),
            Some("http://node.example:38332")
        );
        assert_eq!(
            url(ParentChainType::Regtest).as_deref(),
            Some("http://localhost:18443")
        );
        Ok(())
    }
}
