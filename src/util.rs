use crate::constants::{
    FEE_PROGRAM, PUMP_SWAP_PROGRAM_ID, PUMPFUN_PROGRAM, TOKEN_METADATA_PROGRAM,
};
use crate::fee_recipients::{self, FeeRecipients};
use crate::state::{Pool, PoolInfo};
use anyhow::{Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose;
use bytemuck::from_bytes;
use jito_sdk_rust::JitoJsonRpcSDK;
use log::info;
use rand::Rng;
use serde_json::json;
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::bs58;
use solana_sdk::instruction::Instruction;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Keypair;
use solana_sdk::transaction::Transaction;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant};

/// Round-robin pool of Jito JSON-RPC clients with per-region cooldown.
///
/// Each call to [`JitoPool::next_client`] reserves the next slot for one bundle
/// send, optionally waiting if that region is still cooling down.
pub struct JitoPool {
    clients: Vec<Arc<JitoJsonRpcSDK>>,
    last: Mutex<Vec<Instant>>,
    interval: Duration,
    rr: AtomicUsize,
}

impl JitoPool {
    /// Build a round-robin Jito client pool.
    ///
    /// Returns an error when `endpoints` is empty so callers fail during
    /// configuration instead of panicking on the first send attempt.
    pub fn new(endpoints: &[&str], uuid: Option<String>, interval: Duration) -> Result<Self> {
        if endpoints.is_empty() {
            anyhow::bail!("JitoPool requires at least one endpoint");
        }

        let clients = endpoints
            .iter()
            .map(|b| Arc::new(JitoJsonRpcSDK::new(&format!("{}/api/v1", b), uuid.clone())))
            .collect::<Vec<_>>();
        let last = Mutex::new(vec![Instant::now(); clients.len()]);
        Ok(Self {
            clients,
            last,
            interval,
            rr: AtomicUsize::new(0),
        })
    }

    /// Returns the next available client (round-robin, 1 call = 1 reservation).
    /// Waits if that region is still within its cooldown window.
    pub async fn next_client(&self) -> Arc<JitoJsonRpcSDK> {
        let i = self.rr.fetch_add(1, Ordering::Relaxed) % self.clients.len();

        loop {
            let wait_opt = {
                let mut last = self.last.lock().await;
                let now = Instant::now();
                if now >= last[i] {
                    last[i] = now + self.interval;
                    None
                } else {
                    Some(last[i] - now)
                }
            };

            match wait_opt {
                Some(wait) => tokio::time::sleep(wait).await,
                None => break,
            }
        }

        Arc::clone(&self.clients[i])
    }
}

/// Fetch a pool account from chain and decode it into a [`PoolInfo`],
/// auto-detecting each side's token program from the mint account owners.
///
/// Issues two RPC calls: one for the pool, one batched `getMultipleAccounts`
/// for the base and quote mints. If you already know the token program for
/// every pool you'll touch, prefer
/// [`load_pool_with_token_program`] (or the
/// [`PumpSwapClient::load_pool`](crate::client::PumpSwapClient::load_pool)
/// method when the client was constructed with a pinned token program) to
/// skip the second RPC call.
pub async fn load_pool(pool_pubkey: &Pubkey, rpc: &RpcClient) -> Result<PoolInfo> {
    load_pool_with_token_program(pool_pubkey, rpc, None).await
}

/// Same as [`load_pool`], but `token_program` (when `Some`) is used for both
/// base and quote sides instead of detecting them via `getMultipleAccounts`.
/// Saves one RPC call when the caller knows their pools are uniform.
pub async fn load_pool_with_token_program(
    pool_pubkey: &Pubkey,
    rpc: &RpcClient,
    token_program: Option<Pubkey>,
) -> Result<PoolInfo> {
    let data = rpc.get_account_data(pool_pubkey).await?;

    let (base_token_program, quote_token_program) = match token_program {
        Some(p) => (p, p),
        None => {
            let pool_size = size_of::<Pool>();
            if data.len() < pool_size + 8 {
                anyhow::bail!(
                    "Data size mismatch: expected at least {}, got {}",
                    pool_size + 8,
                    data.len()
                );
            }
            let pool_data = *from_bytes::<Pool>(&data[8..pool_size + 8]);
            let mint_accounts = rpc
                .get_multiple_accounts(&[pool_data.base_mint, pool_data.quote_mint])
                .await?;
            let base = mint_accounts[0]
                .as_ref()
                .map(|a| a.owner)
                .unwrap_or(spl_token::ID);
            let quote = mint_accounts[1]
                .as_ref()
                .map(|a| a.owner)
                .unwrap_or(spl_token::ID);
            (base, quote)
        }
    };

    PoolInfo::from_account_data(*pool_pubkey, &data, base_token_program, quote_token_program)
}

/// Returns the classic SPL Token associated token account for `(owner,
/// mint)`, optionally bundled with an idempotent instruction to create it.
///
/// This is a convenience wrapper around the more general
/// [`create_ata_token_or_not_with_program`] that defaults to
/// `spl_token::ID`. For Token-2022 mints, use the `_with_program` variant
/// (or thread `pool_info.base_token_program` from
/// [`PumpSwapClient::load_pool`](crate::client::PumpSwapClient::load_pool),
/// which auto-detects).
pub fn create_ata_token_or_not(
    payer: &Pubkey,
    mint: &Pubkey,
    owner: &Pubkey,
    create: bool,
) -> (Pubkey, Option<Instruction>) {
    create_ata_token_or_not_with_program(payer, mint, owner, &spl_token::ID, create)
}

/// Returns the associated token account for `(owner, mint)` under the given
/// `token_program` (`spl_token::ID` or `spl_token_2022::ID`), optionally
/// bundled with an idempotent instruction to create it.
pub fn create_ata_token_or_not_with_program(
    payer: &Pubkey,
    mint: &Pubkey,
    owner: &Pubkey,
    token_program: &Pubkey,
    create: bool,
) -> (Pubkey, Option<Instruction>) {
    let token_acc = spl_associated_token_account::get_associated_token_address_with_program_id(
        owner,
        mint,
        token_program,
    );
    if !create {
        return (token_acc, None);
    }
    (
        token_acc,
        Some(
            spl_associated_token_account::instruction::create_associated_token_account_idempotent(
                payer,
                owner,
                mint,
                token_program,
            ),
        ),
    )
}

/// Generates a fresh public key derived from `from_public_key` using a random
/// 32-char seed and returns `(pubkey, seed)`. Used to allocate ephemeral WSOL
/// accounts owned by the caller.
pub fn gen_pubkey_with_seed(from_public_key: &Pubkey) -> Result<(Pubkey, String)> {
    let mut rng = rand::rng();
    let mut seed_bytes = [0u8; 32];
    rng.fill_bytes(&mut seed_bytes);

    let seed = bs58::encode(seed_bytes)
        .into_string()
        .chars()
        .take(32)
        .collect::<String>();

    let public_key = Pubkey::create_with_seed(from_public_key, &seed, &spl_token::id())?;
    Ok((public_key, seed))
}

/// PDA: `["pool", index_le_bytes, creator, base_mint, quote_mint]` under pump-amm.
pub fn calc_pool_pda(creator: &Pubkey, base_mint: &Pubkey, quote_mint: &Pubkey) -> (Pubkey, u8) {
    calc_pool_pda_with_index(0, creator, base_mint, quote_mint)
}

/// PDA: `["pool", index_le_bytes, creator, base_mint, quote_mint]` under pump-amm.
pub fn calc_pool_pda_with_index(
    index: u16,
    creator: &Pubkey,
    base_mint: &Pubkey,
    quote_mint: &Pubkey,
) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[
            b"pool",
            &index.to_le_bytes(),
            creator.as_ref(),
            base_mint.as_ref(),
            quote_mint.as_ref(),
        ],
        &PUMP_SWAP_PROGRAM_ID,
    )
}

/// PDA: `["pool_lp_mint", pool]` under pump-amm.
pub fn calc_lp_mint_pda(pool: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[b"pool_lp_mint", pool.as_ref()], &PUMP_SWAP_PROGRAM_ID)
}

/// User's LP token account (Token-2022 ATA over `(creator, lp_mint)`).
pub fn calc_user_pool_token_account(creator: &Pubkey, lp_mint: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[
            creator.as_ref(),
            spl_token_2022::ID.as_ref(),
            lp_mint.as_ref(),
        ],
        &spl_associated_token_account::ID,
    )
}

/// Deep-clones a slice of `Keypair`s — `Keypair` itself is not `Clone`.
pub fn clone_keypairs(slice: &[Keypair]) -> Result<Vec<Keypair>> {
    slice
        .iter()
        .map(|kp| {
            Keypair::try_from(&kp.to_bytes()[..])
                .map_err(|e| anyhow!("Failed to clone keypair: {}", e))
        })
        .collect()
}

/// Submit a Jito bundle (base64-encoded) via the given Jito SDK client.
pub async fn send_jito_bundle(txs: Vec<Transaction>, jito_sdk: Arc<JitoJsonRpcSDK>) -> Result<()> {
    let serialized_txs = txs
        .iter()
        .map(|tx| {
            let bytes = bincode::serde::encode_to_vec(tx, bincode::config::legacy())?;
            Ok(general_purpose::STANDARD.encode(bytes))
        })
        .collect::<Result<Vec<_>>>()?;
    let bundle = json!(serialized_txs);
    let params = json!([bundle, { "encoding": "base64" }]);
    info!(
        "Sending bundle with {} transaction(s)...",
        serialized_txs.len()
    );
    let response = jito_sdk.send_bundle(Some(params), None).await?;
    let bundle_uuid = response["result"]
        .as_str()
        .ok_or_else(|| anyhow!("Failed to get bundle UUID from response"))?;
    info!("Bundle sent with UUID: {}", bundle_uuid);
    Ok(())
}

/// Send a Jito bundle through a [`JitoPool`] with retries.
pub async fn send_bundle_with_retry(
    bundle: Vec<Transaction>,
    jito_pool: Arc<JitoPool>,
    max_retries: u64,
) -> Result<()> {
    let mut attempt = 1;
    loop {
        match send_jito_bundle(bundle.clone(), jito_pool.next_client().await).await {
            Ok(_) => {
                info!("Bundle sent successfully on attempt {}", attempt);
                return Ok(());
            }
            Err(e) => {
                attempt += 1;
                if attempt >= max_retries {
                    return Err(anyhow!(
                        "Failed to send after {} retries: {:?}",
                        max_retries,
                        e
                    ));
                }
                info!("Send failed, retry {}/{}", attempt, max_retries);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// PDA: `["user_volume_accumulator", user]` under pump-amm.
pub fn find_user_vol_accumulator(user: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[b"user_volume_accumulator", user.as_ref()],
        &PUMP_SWAP_PROGRAM_ID,
    )
    .0
}

/// PDA: `["creator_vault", coin_creator]` under pump-amm.
pub fn find_coin_creator_vault_authority(coin_creator: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[b"creator_vault", coin_creator.as_ref()],
        &PUMP_SWAP_PROGRAM_ID,
    )
    .0
}

/// Standard SPL associated token account for `(authority, quote_mint)` under
/// `quote_token_program`. For pump-amm the quote is typically WSOL on
/// `spl_token::ID`.
pub fn find_coin_creator_vault_ata(
    coin_creator_vault_authority: &Pubkey,
    quote_token_program: &Pubkey,
    quote_mint: &Pubkey,
) -> Pubkey {
    spl_associated_token_account::get_associated_token_address_with_program_id(
        coin_creator_vault_authority,
        quote_mint,
        quote_token_program,
    )
}

/// PDA: `["fee_config", pump_amm_program_id]` under the pump fee program.
pub fn fee_config_pda() -> Pubkey {
    Pubkey::find_program_address(
        &[b"fee_config", PUMP_SWAP_PROGRAM_ID.as_ref()],
        &FEE_PROGRAM,
    )
    .0
}

/// PDA: `["sharing-config", mint]` under the [`FEE_PROGRAM`].
///
/// Address of the coin's [`SharingConfig`](crate::state::SharingConfig).
/// Note the seed is hyphenated, unlike `fee_config`'s underscore.
///
/// The account only exists for coins whose creator fees have been split; for
/// everything else the derived address is empty.
pub fn sharing_config_pda(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"sharing-config", mint.as_ref()], &FEE_PROGRAM).0
}

/// PDA: `["bonding-curve", mint]` under pump.fun.
///
/// The coin's bonding curve. Required by pump.fun's `distribute_creator_fees`,
/// which reads the curve's `creator` to derive the creator vault.
pub fn bonding_curve_pda(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"bonding-curve", mint.as_ref()], &PUMPFUN_PROGRAM).0
}

/// PDA: `["creator-vault", creator]` under pump.fun.
///
/// Where `transfer_creator_fees_to_pump` deposits and
/// `distribute_creator_fees` pays out from. Note the hyphen: pump-amm's own
/// vault authority uses `"creator_vault"` with an underscore, and the two
/// derive different addresses from the same creator — see
/// [`find_coin_creator_vault_authority`].
///
/// `creator` is the pump.fun `BondingCurve.creator`, which for a fee-sharing
/// coin is the coin's [`sharing_config_pda`].
pub fn pump_creator_vault_pda(creator: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"creator-vault", creator.as_ref()], &PUMPFUN_PROGRAM).0
}

/// PDA: `["pool-authority", mint]` under pump.fun.
///
/// The `creator` of the pump-amm pool a coin graduates into, which is what
/// makes that pool's address derivable from the mint. See
/// [`canonical_pool_pda`].
pub fn pump_pool_authority_pda(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"pool-authority", mint.as_ref()], &PUMPFUN_PROGRAM).0
}

/// Address of the pump-amm pool `mint` graduates into: index 0, created by
/// [`pump_pool_authority_pda`], with `mint` as base.
///
/// The address derives whether or not the coin has graduated, so check that
/// the account exists.
pub fn canonical_pool_pda(mint: &Pubkey, quote_mint: &Pubkey) -> Pubkey {
    calc_pool_pda(&pump_pool_authority_pda(mint), mint, quote_mint).0
}

/// PDA: `["metadata", metaplex_program, mint]` under the
/// [`TOKEN_METADATA_PROGRAM`].
///
/// The mint's Metaplex metadata account, read by `set_coin_creator`.
///
/// The address derives for any mint, but the account only exists where
/// Metaplex metadata was actually minted: pump.fun coins issued on
/// Token-2022 carry their metadata as a mint extension instead, and for those
/// the derived address is empty.
pub fn token_metadata_pda(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[b"metadata", TOKEN_METADATA_PROGRAM.as_ref(), mint.as_ref()],
        &TOKEN_METADATA_PROGRAM,
    )
    .0
}

/// PDA: `["pool-v2", base_mint]` under pump-amm. Required as a remaining
/// account on Buy/Sell when `pool.coin_creator != Pubkey::default()`.
pub fn pool_v2_pda(base_mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"pool-v2", base_mint.as_ref()], &PUMP_SWAP_PROGRAM_ID).0
}

/// ATA owned by `user_volume_accumulator(user)` for the given quote mint and
/// token program. Used as a remaining account on Buy/Sell when the pool is
/// flagged as a cashback coin.
pub fn user_volume_accumulator_quote_ata(
    user: &Pubkey,
    quote_mint: &Pubkey,
    quote_token_program: &Pubkey,
) -> Pubkey {
    spl_associated_token_account::get_associated_token_address_with_program_id(
        &find_user_vol_accumulator(user),
        quote_mint,
        quote_token_program,
    )
}

/// Pick a random `protocol_fee_recipient` for a pool that is not in Mayhem
/// mode. The program accepts any key in `GlobalConfig.protocol_fee_recipients`.
///
/// Draws from the lists installed with
/// [`PumpSwapClient::refresh_fee_recipients`](crate::PumpSwapClient::refresh_fee_recipients),
/// [`update_fee_recipients`](crate::update_fee_recipients) or
/// [`set_fee_recipients`](crate::set_fee_recipients). Until one of them has
/// run it draws from the compiled-in
/// [`PROTOCOL_FEE_RECIPIENTS`](crate::PROTOCOL_FEE_RECIPIENTS), which goes
/// stale when the program admin replaces the list. See
/// [`fee_recipients`](mod@crate::fee_recipients).
pub fn pick_protocol_fee_recipient() -> Pubkey {
    fee_recipients::pick(FeeRecipients::protocol)
}

/// Pick a random reserved fee recipient, the protocol fee recipient of a
/// Mayhem-mode pool. Same source as [`pick_protocol_fee_recipient`], with
/// [`RESERVED_FEE_RECIPIENTS`](crate::RESERVED_FEE_RECIPIENTS) as the fallback.
pub fn pick_reserved_fee_recipient() -> Pubkey {
    fee_recipients::pick(FeeRecipients::reserved)
}

/// Pick the protocol fee recipient accepted by the pool's mode.
pub fn pick_protocol_fee_recipient_for_pool(is_mayhem_mode: bool) -> Pubkey {
    fee_recipients::pick(|lists| lists.for_pool(is_mayhem_mode))
}

/// Pick a random `buyback_fee_recipient`. Required as a remaining account on
/// every Buy and Sell. Same source as [`pick_protocol_fee_recipient`], with
/// [`BUYBACK_FEE_RECIPIENTS`](crate::BUYBACK_FEE_RECIPIENTS) as the fallback.
pub fn pick_buyback_fee_recipient() -> Pubkey {
    fee_recipients::pick(FeeRecipients::buyback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jito_pool_rejects_empty_endpoint_list() {
        assert!(JitoPool::new(&[], None, Duration::from_millis(0)).is_err());
    }

    #[test]
    fn indexed_pool_pda_keeps_zero_index_backward_compatible() {
        let creator = Pubkey::new_from_array([1; 32]);
        let base = Pubkey::new_from_array([2; 32]);
        let quote = Pubkey::new_from_array([3; 32]);

        assert_eq!(
            calc_pool_pda(&creator, &base, &quote),
            calc_pool_pda_with_index(0, &creator, &base, &quote)
        );
        assert_ne!(
            calc_pool_pda(&creator, &base, &quote).0,
            calc_pool_pda_with_index(1, &creator, &base, &quote).0
        );
    }
}
