//! Zcash wallet management for timestamping
//!
//! Provides wallet initialization, sync, and transaction creation
//! for timestamping operations on the Zcash blockchain.

use std::collections::HashMap;

use bip0039::{English, Mnemonic};
use rand10::rand_core::UnwrapErr;
use rand10::rngs::SysRng;
use tonic::transport::{Channel, ClientTlsConfig};
use tracing::{debug, info, warn};
use zcash_client_backend::data_api::wallet::{
    ConfirmationsPolicy, SpendingKeys, create_proposed_transactions,
    propose_standard_transfer_to_address,
};
use zcash_client_backend::data_api::{AccountBirthday, AccountPurpose, WalletRead, WalletWrite};
use zcash_client_backend::decrypt_transaction;
use zcash_client_backend::fees::StandardFeeRule;
use zcash_client_backend::keys::UnifiedSpendingKey;
use zcash_client_backend::proposal::MaxTransactionSize;
use zcash_client_backend::proto::service::{
    self, ChainSpec, RawTransaction, TxFilter, compact_tx_streamer_client::CompactTxStreamerClient,
};
use zcash_client_backend::sync::run as sync_run;
use zcash_client_backend::wallet::OvkPolicy;
use crate::block_cache::MemBlockCache;
use zcash_client_sqlite::WalletDb;
use zcash_client_sqlite::error::SqliteClientError;
use zcash_client_sqlite::util::SystemClock;
use zcash_client_sqlite::wallet::init::init_wallet_db;
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_primitives::transaction::Transaction;
use zcash_proofs::prover::LocalTxProver;
use zcash_protocol::ShieldedPool;
use zcash_protocol::consensus::{BlockHeight, BranchId, NetworkUpgrade, Parameters, TEST_NETWORK};
use zcash_protocol::memo::MemoBytes;
use zcash_protocol::value::Zatoshis;
use zip32::AccountId;

use crate::config::ZcashConfig;
use crate::memo::{create_timestamp_memo, parse_timestamp_memo};

const SYNC_BATCH_SIZE: u32 = 1000;

/// Result of creating a timestamp transaction
pub struct TimestampTxResult {
    /// Transaction ID as string
    pub txid: String,
    /// Transaction ID as bytes (internal byte order)
    pub txid_bytes: [u8; 32],
}

/// Result of sending a transaction
pub struct SendResult {
    /// Transaction ID as string
    pub txid: String,
    /// Fee paid in zatoshis
    pub fee: u64,
}

/// Result of waiting for transaction confirmation
pub struct ConfirmationResult {
    /// Block height where transaction was confirmed
    pub block_height: u32,
    /// Block timestamp (Unix timestamp)
    pub block_time: u32,
}

/// Balance breakdown by shielded pool
#[derive(Default)]
pub struct BalanceBreakdown {
    /// Transparent pool balance in zatoshis
    pub transparent: u64,
    /// Sapling pool balance in zatoshis
    pub sapling: u64,
    /// Orchard pool balance in zatoshis
    pub orchard: u64,
    /// Ironwood pool balance in zatoshis (NU6.3+; uses Orchard keys)
    pub ironwood: u64,
}

/// Result of verifying a timestamp transaction
pub struct VerificationResult {
    /// Whether the verification was successful
    pub valid: bool,
    /// The hash found in the memo (if any)
    pub memo_hash: Option<[u8; 32]>,
    /// Error message if verification failed
    pub error: Option<String>,
}

/// Transaction record for display
#[derive(Debug, Clone)]
pub struct TransactionRecord {
    /// Transaction ID as hex string
    pub txid: String,
    /// Amount in zatoshis (negative for sent)
    pub amount: i64,
    /// Unix timestamp (approximate from block height)
    pub timestamp: u64,
    /// Whether this is a sent transaction
    pub is_sent: bool,
    /// Memo text if available
    pub memo: Option<String>,
}

/// OS randomness source, infallible wrapper as required by `WalletDb` (rand 0.10).
type ZotsRng = UnwrapErr<SysRng>;

type ZotsWalletDb =
    WalletDb<rusqlite::Connection, zcash_protocol::consensus::TestNetwork, SystemClock, ZotsRng>;

/// Pool that receives change from a timestamp transaction at `height`.
///
/// Since NU6.3 the Orchard pool no longer accepts deposits (Ironwood replaces it,
/// using the same Orchard keys), and since NU8 Sapling deposits are frozen.
fn change_pool_at(height: BlockHeight) -> ShieldedPool {
    if TEST_NETWORK.is_nu_active(NetworkUpgrade::Nu6_3, height) {
        ShieldedPool::Ironwood
    } else {
        ShieldedPool::Orchard
    }
}

/// Helper to build and sign transaction with proper type annotations
fn build_and_sign_transaction(
    db: &mut ZotsWalletDb,
    params: &zcash_protocol::consensus::TestNetwork,
    prover: &LocalTxProver,
    spending_keys: &SpendingKeys,
    proposal: &zcash_client_backend::proposal::Proposal<
        StandardFeeRule,
        zcash_client_sqlite::ReceivedNoteId,
    >,
) -> anyhow::Result<::nonempty::NonEmpty<zcash_protocol::TxId>> {
    let mut rng = UnwrapErr(SysRng);
    create_proposed_transactions::<
        ZotsWalletDb,
        zcash_protocol::consensus::TestNetwork,
        zcash_client_backend::data_api::wallet::input_selection::GreedyInputSelectorError,
        StandardFeeRule,
        zcash_client_backend::fees::ChangeError<
            SqliteClientError,
            zcash_client_sqlite::ReceivedNoteId,
        >,
        zcash_client_sqlite::ReceivedNoteId,
    >(
        db,
        params,
        &SystemClock,
        &mut rng,
        prover,
        prover,
        spending_keys,
        OvkPolicy::Sender,
        proposal,
        None, // default expiry height
    )
    .map_err(|e| anyhow::anyhow!("Failed to create transaction: {e:?}"))
}

/// Zcash wallet for timestamping operations
pub struct ZotsWallet {
    config: ZcashConfig,
    db: ZotsWalletDb,
    client: CompactTxStreamerClient<Channel>,
    seed: [u8; 64],
}

impl ZotsWallet {
    /// Create a new wallet instance
    ///
    /// Initializes the wallet database and connects to lightwalletd.
    pub async fn new(config: ZcashConfig) -> anyhow::Result<Self> {
        // Create data directory
        config.ensure_data_dir()?;

        // Parse seed phrase
        let mnemonic = Mnemonic::<English>::from_phrase(&config.seed_phrase)
            .map_err(|e| anyhow::anyhow!("Invalid seed phrase: {e:?}"))?;
        let seed = mnemonic.to_seed("");

        // Initialize wallet database
        let db_path = config.wallet_db_path();
        let mut db = WalletDb::for_path(&db_path, TEST_NETWORK, SystemClock, UnwrapErr(SysRng))?;
        init_wallet_db(&mut db, None)?;

        // Connect to lightwalletd with TLS
        let tls_config = ClientTlsConfig::new().with_native_roots();
        let channel = tonic::transport::Endpoint::from_shared(config.lightwalletd_url.clone())?
            .tls_config(tls_config)?
            .connect()
            .await?;
        let client = CompactTxStreamerClient::new(channel);

        Ok(Self {
            config,
            db,
            client,
            seed,
        })
    }

    /// Initialize the wallet account if it doesn't exist
    ///
    /// Creates the account from seed and imports it into the wallet database.
    pub async fn init_account(&mut self) -> anyhow::Result<()> {
        // Check if account already exists
        let accounts = self.db.get_account_ids()?;
        if !accounts.is_empty() {
            return Ok(());
        }

        // Create unified spending key from seed
        let account_id = AccountId::ZERO;
        let usk = UnifiedSpendingKey::from_seed(&TEST_NETWORK, &self.seed, account_id)
            .map_err(|e| anyhow::anyhow!("Failed to derive spending key: {e:?}"))?;
        let ufvk = usk.to_unified_full_viewing_key();

        // Get birthday tree state from lightwalletd
        let birthday_height = self.config.birthday_height;
        let request = service::BlockId {
            height: birthday_height.saturating_sub(1),
            ..Default::default()
        };
        let treestate = self.client.get_tree_state(request).await?.into_inner();

        let birthday = AccountBirthday::from_treestate(treestate, None)
            .map_err(|_| anyhow::anyhow!("Failed to create birthday from tree state"))?;

        // Import account into wallet
        self.db.import_account_ufvk(
            "zots-wallet",
            &ufvk,
            &birthday,
            AccountPurpose::Spending { derivation: None },
            None,
        )?;

        Ok(())
    }

    /// Reset and reinitialize wallet with a new birthday height
    ///
    /// This is useful if the birthday height was set too high and transactions were missed.
    /// WARNING: This will delete the existing wallet database!
    pub async fn reset_wallet(&mut self) -> anyhow::Result<()> {
        let db_path = self.config.wallet_db_path();
        Err(anyhow::anyhow!(
            "To reset the wallet, delete the database file at: {db_path:?}\n\
            Then set ZOTS_BIRTHDAY_HEIGHT to an earlier block and restart."
        ))
    }

    /// Sync wallet with the blockchain
    ///
    /// Downloads compact blocks and scans for transactions belonging to this wallet.
    pub async fn sync(&mut self) -> anyhow::Result<()> {
        // Use in-memory block cache for sync
        let db_cache = MemBlockCache::new();

        // Run the sync - downloads blocks and scans for our transactions
        sync_run(
            &mut self.client,
            &TEST_NETWORK,
            &db_cache,
            &mut self.db,
            SYNC_BATCH_SIZE,
        )
        .await
        .map_err(|e| anyhow::anyhow!("Sync failed: {e:?}"))?;

        Ok(())
    }

    /// Get current block height from lightwalletd
    pub async fn get_block_height(&mut self) -> anyhow::Result<u64> {
        let response = self
            .client
            .get_latest_block(ChainSpec::default())
            .await?
            .into_inner();
        Ok(response.height)
    }

    /// Get wallet balance in zatoshis
    pub fn get_balance(&self) -> anyhow::Result<u64> {
        let summary = self.db.get_wallet_summary(ConfirmationsPolicy::MIN)?;
        match summary {
            Some(s) => {
                let mut total = Zatoshis::ZERO;
                for balance in s.account_balances().values() {
                    total = (total + balance.total())
                        .ok_or_else(|| anyhow::anyhow!("Balance overflow"))?;
                }
                Ok(u64::from(total))
            }
            None => Ok(0),
        }
    }

    /// Get detailed balance breakdown by pool
    pub fn get_balance_breakdown(&self) -> anyhow::Result<BalanceBreakdown> {
        let summary = self.db.get_wallet_summary(ConfirmationsPolicy::MIN)?;
        match summary {
            Some(s) => {
                let mut breakdown = BalanceBreakdown::default();
                for balance in s.account_balances().values() {
                    breakdown.transparent +=
                        u64::from(balance.unshielded_balance().spendable_value());
                    breakdown.sapling += u64::from(balance.sapling_balance().spendable_value());
                    breakdown.orchard += u64::from(balance.orchard_balance().spendable_value());
                    breakdown.ironwood +=
                        u64::from(balance.ironwood_balance().spendable_value());
                }
                Ok(breakdown)
            }
            None => Ok(BalanceBreakdown::default()),
        }
    }

    /// Get receiving address
    pub fn get_address(&self) -> anyhow::Result<String> {
        let accounts = self.db.get_account_ids()?;
        let account_id = accounts
            .first()
            .ok_or_else(|| anyhow::anyhow!("No account found - run init_account first"))?;

        let addresses = self.db.list_addresses(*account_id)?;

        if addresses.is_empty() {
            return Err(anyhow::anyhow!("No addresses found for account"));
        }

        let address_record = addresses.first().unwrap();
        let address = address_record.address();
        Ok(address.to_zcash_address(&TEST_NETWORK).to_string())
    }

    /// Generate a new diversified receiving address
    ///
    /// Creates a new unlinkable address derived from the same key.
    /// All diversified addresses route to the same wallet.
    pub fn get_new_address(&mut self) -> anyhow::Result<String> {
        use zcash_keys::keys::{ReceiverRequirement, UnifiedAddressRequest};
        use zcash_protocol::consensus::NetworkType;

        let accounts = self.db.get_account_ids()?;
        let account_id = accounts
            .first()
            .ok_or_else(|| anyhow::anyhow!("No account found - run init_account first"))?;

        // Request a new unified address with Orchard and Sapling receivers (no transparent)
        let request = UnifiedAddressRequest::unsafe_custom(
            ReceiverRequirement::Require,
            ReceiverRequirement::Require,
            ReceiverRequirement::Omit,
        );
        let (address, _diversifier_index) = self
            .db
            .get_next_available_address(*account_id, request)?
            .ok_or_else(|| anyhow::anyhow!("Failed to generate new address"))?;

        Ok(address.to_zcash_address(NetworkType::Test).to_string())
    }

    /// Get all addresses for the wallet
    pub fn get_all_addresses(&self) -> anyhow::Result<Vec<String>> {
        let accounts = self.db.get_account_ids()?;
        let account_id = accounts
            .first()
            .ok_or_else(|| anyhow::anyhow!("No account found - run init_account first"))?;

        let addresses = self.db.list_addresses(*account_id)?;

        Ok(addresses
            .iter()
            .map(|addr| addr.address().to_zcash_address(&TEST_NETWORK).to_string())
            .collect())
    }

    /// Shield transparent funds to Orchard
    ///
    /// Moves funds from transparent pool to shielded Orchard pool.
    #[allow(dead_code)]
    pub async fn shield_transparent_funds(&mut self) -> anyhow::Result<String> {
        // Shielding was never implemented (the proposal was built and discarded).
        // TODO: implement with `propose_shielding_to_pool` + `create_proposed_transactions`.
        Err(anyhow::anyhow!(
            "Shielding requires zk-SNARK provers (not yet integrated).\n\
            Please use Zingo or zcashd to shield your funds."
        ))
    }

    /// Create and broadcast a timestamp transaction
    ///
    /// Creates a shielded transaction with the file hash in the memo field,
    /// then broadcasts it to the Zcash network.
    pub async fn create_timestamp_tx(
        &mut self,
        hash: &[u8; 32],
    ) -> anyhow::Result<TimestampTxResult> {
        let accounts = self.db.get_account_ids()?;
        let account_id = accounts
            .first()
            .ok_or_else(|| anyhow::anyhow!("No account found"))?;
        info!(
            "Creating timestamp transaction for account {:?}",
            account_id
        );

        // Check balance - iterate over all account balances (consistent with get_balance_breakdown)
        let summary = self.db.get_wallet_summary(ConfirmationsPolicy::MIN)?;
        let (transparent_balance, orchard_balance, sapling_balance, ironwood_balance) =
            match &summary {
                Some(s) => {
                    let mut transparent = 0u64;
                    let mut orchard = 0u64;
                    let mut sapling = 0u64;
                    let mut ironwood = 0u64;
                    for balance in s.account_balances().values() {
                        transparent += u64::from(balance.unshielded_balance().spendable_value());
                        orchard += u64::from(balance.orchard_balance().spendable_value());
                        sapling += u64::from(balance.sapling_balance().spendable_value());
                        ironwood += u64::from(balance.ironwood_balance().spendable_value());
                    }
                    (transparent, orchard, sapling, ironwood)
                }
                None => (0, 0, 0, 0),
            };

        let total_shielded = orchard_balance + sapling_balance + ironwood_balance;
        let min_required = 20000u64; // ZIP-317 minimum fee
        debug!(
            transparent_balance,
            orchard_balance,
            sapling_balance,
            ironwood_balance,
            total_shielded,
            "Wallet balance snapshot (zatoshis)"
        );

        // Need shielded funds to send memo
        if total_shielded < min_required {
            warn!("Insufficient shielded funds for timestamp transaction");
            if transparent_balance >= min_required {
                return Err(anyhow::anyhow!(
                    "Your funds are in the transparent pool.\n\
                    Shield them first using Zingo or zcashd, then try again."
                ));
            }
            return Err(anyhow::anyhow!(
                "Insufficient funds. Run 'zots wallet address' and fund your wallet."
            ));
        }

        // Get the wallet's own address to send to self
        let addresses = self.db.list_addresses(*account_id)?;
        let address = addresses
            .first()
            .ok_or_else(|| anyhow::anyhow!("No address found"))?
            .address()
            .clone();
        debug!("Using internal address {:?} for self-send", address);

        // Create memo with timestamp data
        debug!("Creating timestamp memo payload");
        let memo_data = create_timestamp_memo(hash);
        let memo = MemoBytes::from_bytes(&memo_data)
            .map_err(|_| anyhow::anyhow!("Failed to create memo"))?;

        // Derive spending key
        debug!("Deriving unified spending key for transaction");
        let usk = UnifiedSpendingKey::from_seed(&TEST_NETWORK, &self.seed, AccountId::ZERO)
            .map_err(|e| anyhow::anyhow!("Failed to derive spending key: {e:?}"))?;

        // Create proposal for self-send with memo
        // Send dust amount (just to carry the memo)
        let dust_amount = Zatoshis::from_u64(10000).unwrap(); // 0.0001 ZEC
        let change_pool = change_pool_at(BlockHeight::from_u32(self.get_block_height().await? as u32));

        let proposal = propose_standard_transfer_to_address::<_, _, SqliteClientError>(
            &mut self.db,
            &TEST_NETWORK,
            StandardFeeRule::Zip317,
            *account_id,
            ConfirmationsPolicy::MIN,
            &address,
            dust_amount,
            Some(memo),
            None, // no change memo
            change_pool,
            MaxTransactionSize::default(),
            None, // no input locking
            None, // tx version implied by target height
        )
        .map_err(|e| anyhow::anyhow!("Failed to create transaction proposal: {e:?}"))?;
        debug!("Proposal created for self-send with memo");

        // Load bundled Sapling prover (includes proving parameters)
        let prover = LocalTxProver::bundled();
        let spending_keys = SpendingKeys::from_unified_spending_key(usk);
        debug!("Loaded proving parameters and spending keys");

        // Build the transaction using helper to handle complex type inference
        let txids = build_and_sign_transaction(
            &mut self.db,
            &TEST_NETWORK,
            &prover,
            &spending_keys,
            &proposal,
        )?;
        debug!("Transaction built and signed");

        // NonEmpty guarantees at least one element
        let txid = *txids.first();
        info!("Timestamp transaction built with txid {}", txid);

        // Get the transaction from the database
        let tx = self
            .db
            .get_transaction(txid)?
            .ok_or_else(|| anyhow::anyhow!("Transaction not found in database"))?;

        // Serialize the transaction to bytes
        let mut tx_bytes = Vec::new();
        tx.write(&mut tx_bytes)
            .map_err(|e| anyhow::anyhow!("Failed to serialize transaction: {e:?}"))?;

        // Broadcast transaction
        let raw_tx = RawTransaction {
            data: tx_bytes,
            height: 0, // Will be set by lightwalletd
        };

        let response = self
            .client
            .send_transaction(raw_tx)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to broadcast transaction: {e:?}"))?;

        let send_response = response.into_inner();
        // error_code 0 means success, error_message may contain txid on success
        if send_response.error_code != 0 {
            return Err(anyhow::anyhow!(
                "Transaction rejected (code {}): {}",
                send_response.error_code,
                send_response.error_message
            ));
        }
        debug!(
            "Broadcast response accepted (code {}): {}",
            send_response.error_code, send_response.error_message
        );

        // Return the transaction ID (use Display formatting which reverses bytes for user display)
        let txid_bytes: [u8; 32] = txid.into();
        Ok(TimestampTxResult {
            txid: txid.to_string(), // Uses the Display impl which gives explorer-friendly format
            txid_bytes,
        })
    }

    /// Send ZEC to an address
    ///
    /// Creates and broadcasts a shielded transaction to the specified address.
    /// Optionally includes a memo.
    pub async fn send_to_address(
        &mut self,
        to_address: &str,
        amount_zatoshi: u64,
        memo: Option<Vec<u8>>,
    ) -> anyhow::Result<SendResult> {
        let accounts = self.db.get_account_ids()?;
        let account_id = accounts
            .first()
            .ok_or_else(|| anyhow::anyhow!("No account found"))?;
        info!(
            "Sending {} zatoshis to {} from account {:?}",
            amount_zatoshi, to_address, account_id
        );

        // Check balance - iterate over all account balances (consistent with get_balance_breakdown)
        let summary = self.db.get_wallet_summary(ConfirmationsPolicy::MIN)?;
        let (orchard_balance, sapling_balance, ironwood_balance) = match &summary {
            Some(s) => {
                let mut orchard = 0u64;
                let mut sapling = 0u64;
                let mut ironwood = 0u64;
                for balance in s.account_balances().values() {
                    orchard += u64::from(balance.orchard_balance().spendable_value());
                    sapling += u64::from(balance.sapling_balance().spendable_value());
                    ironwood += u64::from(balance.ironwood_balance().spendable_value());
                }
                (orchard, sapling, ironwood)
            }
            None => (0, 0, 0),
        };

        let total_shielded = orchard_balance + sapling_balance + ironwood_balance;
        let min_required = amount_zatoshi + 20000; // amount + ZIP-317 fee estimate
        debug!(
            orchard_balance,
            sapling_balance, total_shielded, amount_zatoshi, "Balance check for send"
        );

        if total_shielded < min_required {
            return Err(anyhow::anyhow!(
                "Insufficient shielded funds. Need {min_required} zatoshis, have {total_shielded} zatoshis"
            ));
        }

        // Parse the destination address
        use zcash_address::ZcashAddress;
        let parsed_address: ZcashAddress = to_address
            .parse()
            .map_err(|e| anyhow::anyhow!("Invalid address: {e:?}"))?;
        let address = parsed_address
            .convert::<zcash_keys::address::Address>()
            .map_err(|e| anyhow::anyhow!("Address conversion failed: {e:?}"))?;

        // Create memo if provided
        let memo_bytes = if let Some(data) = memo {
            MemoBytes::from_bytes(&data).map_err(|_| anyhow::anyhow!("Invalid memo"))?
        } else {
            MemoBytes::empty()
        };

        // Derive spending key
        debug!("Deriving unified spending key for transaction");
        let usk = UnifiedSpendingKey::from_seed(&TEST_NETWORK, &self.seed, AccountId::ZERO)
            .map_err(|e| anyhow::anyhow!("Failed to derive spending key: {e:?}"))?;

        // Create proposal
        let send_amount =
            Zatoshis::from_u64(amount_zatoshi).map_err(|_| anyhow::anyhow!("Invalid amount"))?;
        let change_pool = change_pool_at(BlockHeight::from_u32(self.get_block_height().await? as u32));

        let proposal = propose_standard_transfer_to_address::<_, _, SqliteClientError>(
            &mut self.db,
            &TEST_NETWORK,
            StandardFeeRule::Zip317,
            *account_id,
            ConfirmationsPolicy::MIN,
            &address,
            send_amount,
            Some(memo_bytes),
            None,
            change_pool,
            MaxTransactionSize::default(),
            None,
            None,
        )
        .map_err(|e| anyhow::anyhow!("Failed to create transaction proposal: {e:?}"))?;

        // Estimate fee (ZIP-317 standard fee)
        let fee = 10000u64; // 0.0001 ZEC - standard minimum fee

        // Load prover and build transaction
        let prover = LocalTxProver::bundled();
        let spending_keys = SpendingKeys::from_unified_spending_key(usk);
        debug!("Building and signing transaction");

        let txids = build_and_sign_transaction(
            &mut self.db,
            &TEST_NETWORK,
            &prover,
            &spending_keys,
            &proposal,
        )?;

        let txid = *txids.first();
        info!("Transaction built with txid {}", txid);

        // Get the transaction and broadcast
        let tx = self
            .db
            .get_transaction(txid)?
            .ok_or_else(|| anyhow::anyhow!("Transaction not found in database"))?;

        let mut tx_bytes = Vec::new();
        tx.write(&mut tx_bytes)
            .map_err(|e| anyhow::anyhow!("Failed to serialize transaction: {e:?}"))?;

        let raw_tx = RawTransaction {
            data: tx_bytes,
            height: 0,
        };

        let response = self
            .client
            .send_transaction(raw_tx)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to broadcast transaction: {e:?}"))?;

        let send_response = response.into_inner();
        if send_response.error_code != 0 {
            return Err(anyhow::anyhow!(
                "Transaction rejected (code {}): {}",
                send_response.error_code,
                send_response.error_message
            ));
        }

        info!("Transaction {} broadcast successfully", txid);
        Ok(SendResult {
            txid: txid.to_string(),
            fee,
        })
    }

    /// Wait for transaction confirmation.
    ///
    /// Polls the lightwalletd tip until the height advances, then returns the
    /// observed height plus a wall-clock timestamp for UX purposes. This is a
    /// lightweight heuristic rather than a consensus-proof of inclusion.
    pub async fn wait_confirmation(
        &mut self,
        txid: &str,
        max_blocks: u32,
    ) -> anyhow::Result<ConfirmationResult> {
        let start_height = self.get_block_height().await?;
        info!(
            "Waiting for confirmation of txid {} starting at height {}",
            txid, start_height
        );

        for _ in 0..max_blocks {
            self.sync().await?;
            let current_height = self.get_block_height().await?;
            debug!(current_height, start_height, "Synced height while waiting");

            if current_height > start_height {
                // Use wall-clock time here; lightwalletd does not return block metadata
                let block_time = chrono::Utc::now().timestamp() as u32;
                return Ok(ConfirmationResult {
                    block_height: current_height as u32,
                    block_time,
                });
            }

            // Wait before next check (Zcash block time ~75 seconds)
            tokio::time::sleep(tokio::time::Duration::from_secs(30)).await;
        }

        Err(anyhow::anyhow!(
            "Transaction {txid} not confirmed within {max_blocks} blocks"
        ))
    }

    /// Get the wallet configuration
    pub fn config(&self) -> &ZcashConfig {
        &self.config
    }

    /// Get recent transactions from the wallet
    ///
    /// Returns a list of recent sent and received transactions.
    /// Note: This opens a separate read-only connection to query the database.
    pub fn get_recent_transactions(&self, limit: usize) -> anyhow::Result<Vec<TransactionRecord>> {
        use rusqlite::Connection;

        let db_path = self.config.wallet_db_path();

        // Open a read-only connection to query transaction history
        let conn =
            Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;

        // Use the v_transactions view which already calculates everything we need
        let mut stmt = conn.prepare(
            "SELECT
                txid,
                mined_height,
                account_balance_delta,
                block_time,
                sent_note_count,
                is_shielding
            FROM v_transactions
            WHERE mined_height IS NOT NULL
            ORDER BY mined_height DESC
            LIMIT ?",
        )?;

        let rows = stmt.query_map([limit as i64], |row| {
            let txid_bytes: Vec<u8> = row.get(0)?;
            let _mined_height: Option<u32> = row.get(1)?;
            let balance_delta: i64 = row.get(2)?;
            let block_time: Option<u32> = row.get(3)?;
            let sent_note_count: i64 = row.get(4)?;
            let is_shielding: bool = row.get(5)?;
            Ok((
                txid_bytes,
                balance_delta,
                block_time,
                sent_note_count,
                is_shielding,
            ))
        })?;

        let mut transactions = Vec::new();
        for (txid_bytes, balance_delta, block_time, sent_note_count, is_shielding) in rows.flatten()
        {
            let mut txid_arr = [0u8; 32];
            if txid_bytes.len() == 32 {
                txid_arr.copy_from_slice(&txid_bytes);
                txid_arr.reverse(); // Reverse for display format
            }
            // Manual hex encoding
            let txid: String = txid_arr.iter().map(|b| format!("{b:02x}")).collect();

            let timestamp = block_time.map(|t| t as u64).unwrap_or(0);

            // Determine if this is a sent transaction:
            // - sent_note_count > 0 means we created outputs for others
            // - is_shielding means we're shielding our own funds (not really "sent")
            // - balance_delta < 0 means we spent more than we received (sent or fee)
            let is_sent = sent_note_count > 0 && !is_shielding;

            transactions.push(TransactionRecord {
                txid,
                amount: balance_delta,
                timestamp,
                is_sent,
                memo: None,
            });
        }

        Ok(transactions)
    }

    /// Verify a timestamp transaction by fetching it from the blockchain
    /// and checking that the memo contains the expected hash.
    ///
    /// The memo is decrypted with the wallet's viewing keys, so callers must
    /// use the same seed (or an exported viewing key) that was used to create
    /// the timestamp transaction. This provides cryptographic verification
    /// that the hash was committed to the Zcash blockchain in the specified
    /// transaction.
    pub async fn verify_timestamp_tx(
        &mut self,
        txid_bytes: &[u8; 32],
        expected_hash: &[u8; 32],
        block_height: Option<u32>,
    ) -> anyhow::Result<VerificationResult> {
        let ufvk = self.unified_full_viewing_key()?;
        verify_with_client(&mut self.client, ufvk, txid_bytes, expected_hash, block_height).await
    }

    /// The account's unified full viewing key, derived from the seed.
    ///
    /// Whoever holds it can decrypt every transaction of this wallet (incoming
    /// and outgoing, with memos) but cannot spend.
    pub fn unified_full_viewing_key(&self) -> anyhow::Result<UnifiedFullViewingKey> {
        let usk = UnifiedSpendingKey::from_seed(&TEST_NETWORK, &self.seed, AccountId::ZERO)
            .map_err(|e| anyhow::anyhow!("Failed to derive spending key: {e:?}"))?;
        Ok(usk.to_unified_full_viewing_key())
    }

    /// The account's unified full viewing key, encoded (ZIP 316, testnet).
    pub fn encoded_unified_full_viewing_key(&self) -> anyhow::Result<String> {
        self.unified_full_viewing_key()?
            .encode(&TEST_NETWORK)
            .map_err(|e| anyhow::anyhow!("Failed to encode viewing key: {e:?}"))
    }
}

/// Connect to lightwalletd over TLS.
async fn connect_lightwalletd(url: &str) -> anyhow::Result<CompactTxStreamerClient<Channel>> {
    let tls_config = ClientTlsConfig::new().with_native_roots();
    let channel = tonic::transport::Endpoint::from_shared(url.to_string())?
        .tls_config(tls_config)?
        .connect()
        .await?;
    Ok(CompactTxStreamerClient::new(channel))
}

/// Decode an encoded unified full viewing key for testnet.
pub fn decode_ufvk(encoded: &str) -> anyhow::Result<UnifiedFullViewingKey> {
    UnifiedFullViewingKey::decode(&TEST_NETWORK, encoded.trim())
        .map_err(|e| anyhow::anyhow!("Invalid unified full viewing key: {e:?}"))
}

/// Verify a timestamp transaction with only a viewing key.
///
/// Needs no seed and no wallet database: it fetches the transaction from
/// lightwalletd and decrypts its outputs with `ufvk`. Anyone the issuer gave
/// its viewing key to can run this independently of the issuer.
pub async fn verify_timestamp_tx_with_ufvk(
    lightwalletd_url: &str,
    ufvk: &UnifiedFullViewingKey,
    txid_bytes: &[u8; 32],
    expected_hash: &[u8; 32],
    block_height: Option<u32>,
) -> anyhow::Result<VerificationResult> {
    let mut client = connect_lightwalletd(lightwalletd_url).await?;
    verify_with_client(&mut client, ufvk.clone(), txid_bytes, expected_hash, block_height).await
}

async fn verify_with_client(
    client: &mut CompactTxStreamerClient<Channel>,
    ufvk: UnifiedFullViewingKey,
    txid_bytes: &[u8; 32],
    expected_hash: &[u8; 32],
    block_height: Option<u32>,
) -> anyhow::Result<VerificationResult> {
    {
        info!("Verifying timestamp transaction");
        debug!(
            block_height,
            "Fetching transaction with expected memo hash ({} bytes)",
            expected_hash.len()
        );

        // Fetch transaction from lightwalletd
        // Note: lightwalletd expects txid in internal byte order (not display order)
        let tx_filter = TxFilter {
            block: None,
            index: 0,
            hash: txid_bytes.to_vec(),
        };

        let response = client
            .get_transaction(tx_filter)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to fetch transaction: {e:?}"))?;

        let raw_tx = response.into_inner();
        debug!("Fetched raw transaction bytes: {}", raw_tx.data.len());
        if raw_tx.data.is_empty() {
            return Ok(VerificationResult {
                valid: false,
                memo_hash: None,
                error: Some("Transaction not found on blockchain".to_string()),
            });
        }

        // Parse the raw transaction with the consensus branch of the block it was
        // mined in (lightwalletd reports it), falling back to the proof's height
        // and then the current tip. A hard-coded branch breaks after each upgrade.
        let parse_height = if raw_tx.height > 0 && raw_tx.height < u64::from(u32::MAX) {
            Some(raw_tx.height as u32)
        } else {
            block_height
        };
        let parse_height = match parse_height {
            Some(h) => BlockHeight::from_u32(h),
            None => BlockHeight::from_u32(
                client.get_latest_block(ChainSpec::default()).await?.into_inner().height as u32,
            ),
        };
        let branch_id = BranchId::for_height(&TEST_NETWORK, parse_height);
        let tx = Transaction::read(&raw_tx.data[..], branch_id)
            .map_err(|e| anyhow::anyhow!("Failed to parse transaction: {e:?}"))?;
        debug!("Transaction parsed; scanning outputs for memo");

        // Create a map of viewing keys for decrypt_transaction
        let mut ufvks: HashMap<u32, UnifiedFullViewingKey> = HashMap::new();
        ufvks.insert(0, ufvk);

        // Get block height for decryption context
        let mined_height = block_height.map(BlockHeight::from_u32);
        let chain_tip = client
            .get_latest_block(ChainSpec::default())
            .await
            .ok()
            .map(|r| BlockHeight::from_u32(r.into_inner().height as u32));

        // Decrypt the transaction to extract memos
        let decrypted = decrypt_transaction(&TEST_NETWORK, mined_height, chain_tip, &tx, &ufvks);

        // Check all decrypted outputs for matching memo
        for output in decrypted.sapling_outputs() {
            if let Some(hash) = parse_timestamp_memo(output.memo().as_slice())
                && hash == *expected_hash
            {
                info!("Found matching memo in Sapling output");
                return Ok(VerificationResult {
                    valid: true,
                    memo_hash: Some(hash),
                    error: None,
                });
            }
        }

        // Check Orchard outputs
        for output in decrypted.orchard_outputs() {
            if let Some(hash) = parse_timestamp_memo(output.memo().as_slice())
                && hash == *expected_hash
            {
                info!("Found matching memo in Orchard output");
                return Ok(VerificationResult {
                    valid: true,
                    memo_hash: Some(hash),
                    error: None,
                });
            }
        }

        // Check Ironwood outputs (NU6.3+: new shielded outputs land in Ironwood,
        // decrypted with the same Orchard keys)
        for output in decrypted.ironwood_outputs() {
            if let Some(hash) = parse_timestamp_memo(output.memo().as_slice())
                && hash == *expected_hash
            {
                info!("Found matching memo in Ironwood output");
                return Ok(VerificationResult {
                    valid: true,
                    memo_hash: Some(hash),
                    error: None,
                });
            }
        }

        // If we have decrypted outputs but none match, verification failed
        let total_outputs = decrypted.sapling_outputs().len()
            + decrypted.orchard_outputs().len()
            + decrypted.ironwood_outputs().len();
        debug!(total_outputs, "No matching memo found in decrypted outputs");

        if total_outputs > 0 {
            Ok(VerificationResult {
                valid: false,
                memo_hash: None,
                error: Some("Transaction found but memo hash does not match".to_string()),
            })
        } else {
            // No outputs could be decrypted - might be from a different wallet
            Ok(VerificationResult {
                valid: false,
                memo_hash: None,
                error: Some(
                    "Could not decrypt transaction outputs. \
                    This may be a transaction from a different wallet."
                        .to_string(),
                ),
            })
        }
    }
}

#[cfg(test)]
mod ufvk_tests {
    use super::*;
    use zcash_protocol::consensus::MAIN_NETWORK;

    /// The public BIP-39 test vector ("abandon" x23 + "art"): not a real wallet.
    const TEST_PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon \
        abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon \
        abandon abandon abandon abandon abandon art";

    fn test_ufvk() -> UnifiedFullViewingKey {
        let seed = Mnemonic::<English>::from_phrase(TEST_PHRASE).unwrap().to_seed("");
        UnifiedSpendingKey::from_seed(&TEST_NETWORK, &seed, AccountId::ZERO)
            .unwrap()
            .to_unified_full_viewing_key()
    }

    #[test]
    fn decode_ufvk_round_trips_a_testnet_key() {
        let encoded = test_ufvk().encode(&TEST_NETWORK).unwrap();
        assert!(encoded.starts_with("uviewtest1"));
        let decoded = decode_ufvk(&format!("  {encoded}\n")).unwrap();
        assert_eq!(decoded.encode(&TEST_NETWORK).unwrap(), encoded);
    }

    #[test]
    fn decode_ufvk_rejects_garbage_and_mainnet_keys() {
        assert!(decode_ufvk("uviewtest1notakey").is_err());
        let seed = Mnemonic::<English>::from_phrase(TEST_PHRASE).unwrap().to_seed("");
        let mainnet = UnifiedSpendingKey::from_seed(&MAIN_NETWORK, &seed, AccountId::ZERO)
            .unwrap()
            .to_unified_full_viewing_key()
            .encode(&MAIN_NETWORK)
            .unwrap();
        assert!(decode_ufvk(&mainnet).is_err());
    }
}
