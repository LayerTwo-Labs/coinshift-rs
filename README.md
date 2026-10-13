# Coinshift

Coinshift is a [BIP300](https://en.bitcoin.it/wiki/BIP_0300)-style sidechain node with a trustless **L2 <-> L1 swap** system. Exchange sidechain (L2) coins for coins on the sidechain's own mainchain (L1). The app includes a JSON-RPC server, CLI, and GUI.

- **Live node:** [coinshift.bip300.xyz](https://coinshift.bip300.xyz)
- **Built by:** [Layer Two Labs](https://layertwolabs.com)

## Supported chains (swaps)

A swap payment goes on the sidechain's own mainchain. Each node checks the payment with the mainchain headers that it holds.

| Network   | Parent chain    | Ticker | Default RPC port | Confirmations |
|-----------|-----------------|--------|------------------|---------------|
| `betanet` | Bitcoin         | BTC    | 8332             | 6             |
| `signet`  | Bitcoin Signet  | sBTC   | 38332            | 3             |
| `regtest` | Bitcoin Regtest | rBTC   | 18443            | 3             |

Configure the L1 RPC via the GUI (**L1 Config**) or CLI (`set-l1-config`). See [docs/ADDING_PARENT_CHAINS.md](docs/ADDING_PARENT_CHAINS.md) for the requirements of a new chain.

## Building

```bash
git clone https://github.com/layertwolabs/coinshift-rs.git
cd coinshift-rs
git submodule update --init
cargo build
```

## Running

```bash
# Start the RPC server (headless)
cargo run --bin coinshift_app -- --headless

# Start the GUI (includes an embedded RPC server)
cargo run --bin coinshift_app

# CLI for interacting with the JSON-RPC server
cargo run --bin coinshift_app_cli
```

## Running multiple instances

Run two or more Coinshift instances on the same machine by giving each its own **data directory**, **RPC address**, and **P2P (net) address**.

| What       | Instance 1 (default)    | Instance 2                          |
|------------|-------------------------|-------------------------------------|
| Data dir   | default                 | `--datadir <path>`                  |
| RPC        | `127.0.0.1:6015`        | `--rpc-addr 127.0.0.1:6016`        |
| P2P        | `0.0.0.0:4015`          | `--net-addr 0.0.0.0:4016`          |
| CLI target | `http://localhost:6015` | `--rpc-url http://localhost:6016`   |

**Example (second instance):**

```bash
cargo run --bin coinshift_app -- --headless \
  --datadir ~/coinshift-instance2 \
  --rpc-addr 127.0.0.1:6016 \
  --net-addr 0.0.0.0:4016
```

```bash
# Talk to the second instance with the CLI
cargo run --bin coinshift_app_cli -- --rpc-url http://localhost:6016 balance
```

## CLI commands

The CLI talks to the Coinshift RPC server (default `http://localhost:6015`). Use `--rpc-url` to override. Run `cargo run --bin coinshift_app_cli <command> --help` for per-command help.

The node writes an RPC token to `.cookie` in its datadir. The CLI reads the token from the default datadir. For another datadir, use `--rpc-cookie-file <path>`. The methods of the public RPC server work without the token.

### Wallet / seed

| Command | Description |
|---------|-------------|
| `backup-mnemonic` | Output mnemonic for backup (new phrase, or from file with `--from-file`) |
| `balance` | Get balance in sats |
| `generate-mnemonic` | Generate a new 12-word mnemonic |
| `get-new-address` | Get a new address |
| `get-wallet-addresses` | List wallet addresses (sorted by base58) |
| `get-wallet-utxos` | List wallet UTXOs |
| `recover-from-mnemonic` | Set seed from `--mnemonic-file` and show addresses + balance (`--passphrase-file` for a BIP39 passphrase) |
| `set-seed-from-mnemonic` | Set wallet seed from `--mnemonic-file` (no extra output, same options as `recover-from-mnemonic`) |
| `sidechain-wealth` | Total sidechain wealth (sats) |

### Deposits / withdrawals / transfers

| Command | Description |
|---------|-------------|
| `create-deposit` | Deposit to address (`--address`, `--value-sats`, `--fee-sats`) |
| `format-deposit-address` | Format a deposit address |
| `transfer` | Transfer to L2 address (`--dest`, `--value-sats`, `--fee-sats`) |
| `withdraw` | Withdraw to mainchain (`--mainchain-address`, `--amount-sats`, `--fee-sats`, `--mainchain-fee-sats`) |
| `pending-withdrawal-bundle` | Show pending withdrawal bundle |
| `latest-failed-withdrawal-bundle-height` | Height of latest failed withdrawal bundle |

### Swaps

| Command | Description |
|---------|-------------|
| `create-swap` | Create L2->L1 swap (`--parent-chain`, `--l1-recipient-address`, amounts, etc.) |
| `accept-swap` | Reserve an open swap for your L2 address, **before** paying on L1 (`--swap-id`) |
| `update-swap-l1-txid` | Set L1 txid and confirmations for a swap |
| `l1-payment-commitment` | Show the `OP_RETURN` data that the L1 payment must have (`--swap-id`, `--l2-claimer-address`) |
| `claim-swap` | Claim swap after L1 confirmations (`--l1-proof` if no L1 node is configured) |
| `list-swaps` | List all swaps |
| `list-swaps-by-recipient` | List swaps for one recipient |
| `get-swap-status` | Status for one swap (`--swap-id`) |
| `reconstruct-swaps` | Rebuild swap state from chain |

### L1 config

| Command | Description |
|---------|-------------|
| `get-l1-config` | Show L1 RPC config (optional `--chain`) |
| `set-l1-config` | Set L1 RPC for a chain (`--parent-chain`, `--url`, `--user`, `--password`) |

### Chain / blocks / peers

| Command | Description |
|---------|-------------|
| `get-blockcount` | Current block count |
| `get-best-mainchain-block-hash` | Best mainchain block hash |
| `get-best-sidechain-block-hash` | Best sidechain block hash |
| `get-block` | Get block by hash |
| `get-bmm-inclusions` | Mainchain blocks that commit to a block hash |
| `list-peers` | List peers |
| `connect-peer` | Connect to peer (`--addr`) |
| `forget-peer` | Remove peer from known peers (`--addr`) |

### Mempool / mining / node

| Command | Description |
|---------|-------------|
| `list-utxos` | List all UTXOs |
| `remove-from-mempool` | Remove tx from mempool (`--txid`) |
| `mine` | Mine a sidechain block (optional `--fee-sats`) |
| `stop` | Stop the node |

### Other

| Command | Description |
|---------|-------------|
| `openapi-schema` | Print OpenAPI schema |

## Documentation

| Doc | Description |
|-----|-------------|
| [docs/SETUP_ORDER.md](docs/SETUP_ORDER.md) | Step-by-step regtest setup (mainchain, enforcer, wallets, mining) |
| [docs/ADDING_PARENT_CHAINS.md](docs/ADDING_PARENT_CHAINS.md) | Supported L1 chains and how to add new ones |
| [docs/COINSHIFT_HOW_IT_WORKS.md](docs/COINSHIFT_HOW_IT_WORKS.md) | Architecture and swap flow |
| [docs/SWAP_MECHANICS.html](docs/SWAP_MECHANICS.html) | Illustrated swap protocol: sequence diagrams, and the consensus / node-local boundary |
| [docs/MANUAL_SETUP_SWAP_REGTEST.md](docs/MANUAL_SETUP_SWAP_REGTEST.md) | Manual regtest + swap (Alice & Bob) |
| [docs/ENFORCER_WALLET_GUIDE.md](docs/ENFORCER_WALLET_GUIDE.md) | Enforcer wallet creation and usage |
| [docs/SETUP_COMMANDS.md](docs/SETUP_COMMANDS.md) | Copy-paste setup commands (signet/regtest) |
| [docs/specs/swap-implementation-spec.md](docs/specs/swap-implementation-spec.md) | Swap implementation specification |
| [docs/specs/L1_PAYMENT_PROOFS.html](docs/specs/L1_PAYMENT_PROOFS.html) | Design of the L1 payment proof in a swap claim |

## Scripts

- **Regtest environment:** [scripts/regtest/](scripts/regtest/) — start mainchain, parentchain, enforcer, mine, fund wallets. See [scripts/README.md](scripts/README.md) and [docs/SETUP_ORDER.md](docs/SETUP_ORDER.md).
- **Other:** `scripts/setup.sh`, `scripts/test_swap.sh`.

## License

All rights reserved unless otherwise noted. See [LICENSE.txt](LICENSE.txt).
