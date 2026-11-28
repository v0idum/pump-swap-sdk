use crate::constants::{
    GLOBAL_CONFIG, GLOBAL_VOLUME_ACCUMULATOR, POOL_ACCOUNT_NEW_SIZE, PUMP_SWAP_PROGRAM_ID,
    WRAPPED_SOL_MINT,
};
use crate::fee_recipients::{FEE_RECIPIENTS_MAX_AGE, fee_recipients_age, update_fee_recipients};
use crate::instruction::{
    create_pool_instruction_with_options, distribute_creator_fees_instruction,
    distribute_creator_fees_v2_instruction, make_buy_exact_quote_in_instruction,
    make_buy_instruction, make_claim_cashback_instruction, make_claim_token_incentives_instruction,
    make_close_user_volume_accumulator_instruction, make_collect_coin_creator_fee_instruction,
    make_deposit_instruction, make_extend_account_instruction,
    make_init_user_volume_accumulator_instruction, make_sell_instruction,
    make_sync_user_volume_accumulator_instruction, sweep_bonding_curve_creator_fee_instruction,
    sweep_pool_creator_fee_instruction, transfer_creator_fees_to_pump_instruction,
    transfer_creator_fees_to_pump_v2_instruction, withdraw_instruction,
};
use crate::math::{
    SwapQuote, can_quote_fees, is_tiered_fee_pool, market_cap_lamports, quote_buy_exact_quote_in,
    quote_sell, token_buy_quote, token_sell_quote,
};
use crate::state::{
    FeeConfig, Fees, GlobalConfig, GlobalVolumeAccumulator, PoolInfo, SharingConfig,
    UserVolumeAccumulator, bonding_curve_creator_fee,
};
use crate::util::{
    bonding_curve_pda, calc_lp_mint_pda, calc_pool_pda_with_index, calc_user_pool_token_account,
    canonical_pool_pda, create_ata_token_or_not_with_program, fee_config_pda,
    find_user_vol_accumulator, gen_pubkey_with_seed, load_pool, sharing_config_pda,
};
use anyhow::{Result, anyhow};
use log::{debug, info, warn};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_sdk::instruction::Instruction;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::rent::Rent;
use solana_sdk::signature::{Keypair, Signer};
use solana_sdk::transaction::Transaction;
use solana_system_interface::instruction as system_instruction;
use spl_associated_token_account::instruction::create_associated_token_account_idempotent;
use spl_token::instruction::{close_account as spl_token_close_account, initialize_account};
use spl_token::solana_program::program_pack::Pack;
use std::ops::Deref;
use tokio::time::{Duration, sleep};

/// Slippage the convenience methods apply, as a fraction.
///
/// Before quotes accounted for fees this had to cover the pool's fee as well,
/// which is why the helpers used 1–10%. Now that [`crate::math`] subtracts the
/// real fee, 50 bps is a slippage budget and nothing else.
pub const DEFAULT_SLIPPAGE: f64 = 0.005;

/// Async client wrapping an [`RpcClient`] with high-level pump-amm helpers.
///
/// `load_pool` auto-detects each side's token program from the on-chain mint
/// accounts, so callers don't need to know whether a given pool lives on the
/// classic `spl_token` program or `spl_token_2022` — pass any pool pubkey
/// and the SDK routes the right program through every downstream operation.
#[derive(Clone)]
pub struct PumpSwapClient<T: Deref<Target = RpcClient>> {
    pub rpc: T,
    pub program_id: Pubkey,
}

impl<T: Deref<Target = RpcClient>> PumpSwapClient<T> {
    pub fn new(rpc: T) -> Self {
        Self {
            rpc,
            program_id: PUMP_SWAP_PROGRAM_ID,
        }
    }

    /// Fetch a pool and decode it into a [`PoolInfo`] (auto-detects the
    /// base/quote token programs by reading each mint account's owner).
    pub async fn load_pool(&self, pool_pubkey: &Pubkey) -> Result<PoolInfo> {
        load_pool(pool_pubkey, &self.rpc).await
    }

    /// Fetch and decode pump-amm's [`GlobalConfig`] account.
    pub async fn fetch_global_config(&self) -> Result<GlobalConfig> {
        let data = self.rpc.get_account_data(&GLOBAL_CONFIG).await?;
        GlobalConfig::from_account_data(&data)
    }

    /// Read [`GlobalConfig`] and install its fee recipient lists for every
    /// swap built in this process from now on. Returns whether any list
    /// changed.
    ///
    /// Swaps name a protocol fee recipient and a buyback fee recipient, and
    /// the program rejects one that is not in `GlobalConfig`. The program
    /// admin can replace the lists at any time, so the lists compiled into the
    /// crate are only a fallback. Call this:
    ///
    /// - once at startup, before building a swap;
    /// - every few minutes in a long-running process;
    /// - at once after a swap fails with `Custom(6013)`,
    ///   `InvalidProtocolFeeRecipient`, or `Custom(6053)`,
    ///   `BuybackFeeRecipientNotAuthorized`, then rebuild the swap.
    ///
    /// The lists are process-wide, so [`Self::build_buy_ixs`],
    /// [`Self::build_sell_ixs`] and the free instruction builders all pick
    /// them up. [`Self::buy`], [`Self::sell`], [`Self::buy_exact_quote_in`]
    /// and the `simulate_*` methods call this themselves when the installed
    /// lists are older than [`FEE_RECIPIENTS_MAX_AGE`].
    ///
    /// On an error nothing is installed and the current lists stay in use.
    /// See [`update_fee_recipients`] for how unset slots are handled.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use std::time::Duration;
    /// # use solana_client::nonblocking::rpc_client::RpcClient;
    /// # use pump_swap_sdk::PumpSwapClient;
    /// # async fn run(rpc: Arc<RpcClient>) -> anyhow::Result<()> {
    /// let client = PumpSwapClient::new(rpc);
    /// client.refresh_fee_recipients().await?;
    ///
    /// let refresher = client.clone();
    /// tokio::spawn(async move {
    ///     loop {
    ///         tokio::time::sleep(Duration::from_secs(600)).await;
    ///         if let Err(err) = refresher.refresh_fee_recipients().await {
    ///             eprintln!("fee recipients not refreshed: {err}");
    ///         }
    ///     }
    /// });
    /// # Ok(()) }
    /// ```
    pub async fn refresh_fee_recipients(&self) -> Result<bool> {
        let config = self.fetch_global_config().await?;
        update_fee_recipients(&config)
    }

    /// Refresh the fee recipient lists if none are installed or the installed
    /// ones are older than [`FEE_RECIPIENTS_MAX_AGE`]. A failed read is logged
    /// and the swap is built from the lists already in use.
    async fn ensure_fee_recipients(&self) {
        if fee_recipients_age().is_some_and(|age| age < FEE_RECIPIENTS_MAX_AGE) {
            return;
        }
        if let Err(err) = self.refresh_fee_recipients().await {
            warn!("fee recipients not refreshed, building from the current lists: {err}");
        }
    }

    /// Fetch and decode the fee program's [`FeeConfig`] account from
    /// [`fee_config_pda`].
    pub async fn fetch_fee_config(&self) -> Result<FeeConfig> {
        let data = self.rpc.get_account_data(&fee_config_pda()).await?;
        FeeConfig::from_account_data(&data)
    }

    /// Fetch and decode pump-amm's [`GlobalVolumeAccumulator`] from
    /// [`GLOBAL_VOLUME_ACCUMULATOR`].
    ///
    /// The live account is zeroed — the token-incentive program is dormant —
    /// so expect empty buckets rather than reading a zero result as a
    /// decoding failure. See [`GlobalVolumeAccumulator`].
    pub async fn fetch_global_volume_accumulator(&self) -> Result<GlobalVolumeAccumulator> {
        let data = self
            .rpc
            .get_account_data(&GLOBAL_VOLUME_ACCUMULATOR)
            .await?;
        GlobalVolumeAccumulator::from_account_data(&data)
    }

    /// Fetch and decode `user`'s [`UserVolumeAccumulator`], the PDA at
    /// [`find_user_vol_accumulator`].
    ///
    /// Returns `Ok(None)` when the PDA does not exist: a user who has never
    /// traded has no accumulator, and one that has been closed through
    /// `close_user_volume_accumulator` no longer has one. That is an ordinary
    /// state, not an error — use
    /// [`UserVolumeAccumulator::empty`] to treat it as all-zero counters.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use solana_client::nonblocking::rpc_client::RpcClient;
    /// # use solana_sdk::pubkey::Pubkey;
    /// # use pump_swap_sdk::PumpSwapClient;
    /// # async fn run(rpc: Arc<RpcClient>, user: Pubkey) -> anyhow::Result<()> {
    /// let client = PumpSwapClient::new(rpc);
    /// match client.fetch_user_volume_accumulator(&user).await? {
    ///     Some(accumulator) => println!(
    ///         "cashback earned {} lamports, {} claimed",
    ///         accumulator.cashback_earned, accumulator.total_cashback_claimed,
    ///     ),
    ///     None => println!("no accumulator yet - this user has never traded"),
    /// }
    /// # Ok(()) }
    /// ```
    pub async fn fetch_user_volume_accumulator(
        &self,
        user: &Pubkey,
    ) -> Result<Option<UserVolumeAccumulator>> {
        let pda = find_user_vol_accumulator(user);
        let account = self
            .rpc
            .get_multiple_accounts(&[pda])
            .await?
            .into_iter()
            .next()
            .flatten();

        account
            .map(|account| UserVolumeAccumulator::from_account_data(&account.data))
            .transpose()
    }

    /// Fetch and decode a coin's [`SharingConfig`] from
    /// [`sharing_config_pda`], or `None` when the coin has no fee split.
    ///
    /// `mint` is the coin's mint — for a pool, the non-SOL side
    /// ([`PoolInfo::token_mint`]). Most coins have no config, so a missing
    /// account is an ordinary result rather than an error; only a present
    /// account that fails to decode returns `Err`.
    pub async fn fetch_sharing_config(&self, mint: &Pubkey) -> Result<Option<SharingConfig>> {
        let account = self
            .rpc
            .get_account_with_commitment(&sharing_config_pda(mint), self.rpc.commitment())
            .await?
            .value;
        account
            .map(|account| SharingConfig::from_account_data(&account.data))
            .transpose()
    }

    /// Fetch both fee-bearing config accounts in a single
    /// `getMultipleAccounts` call, returning `(global_config, fee_config)`.
    ///
    /// Prefer this over calling [`PumpSwapClient::fetch_global_config`] and
    /// [`PumpSwapClient::fetch_fee_config`] back to back: pricing a swap needs
    /// both, and public RPC endpoints rate-limit aggressively.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use solana_client::nonblocking::rpc_client::RpcClient;
    /// # use pump_swap_sdk::PumpSwapClient;
    /// # async fn run(rpc: Arc<RpcClient>) -> anyhow::Result<()> {
    /// let client = PumpSwapClient::new(rpc);
    /// let (global_config, fee_config) = client.fetch_fee_state().await?;
    ///
    /// // Total fee on a SOL-quoted pool at a given market cap. `flat_fees` is
    /// // not a fallback for "no tier matched" — it is the schedule for pools
    /// // the program does not price off the ladder at all, and it is 95 bps
    /// // cheaper than the ladder's base rung.
    /// let market_cap_lamports = 5_000_000_000_000u128;
    /// let quote_mint = pump_swap_sdk::WRAPPED_SOL_MINT;
    /// let total_bps = fee_config
    ///     .fees_for_pool(true, market_cap_lamports, &quote_mint)
    ///     .total_bps();
    ///
    /// println!(
    ///     "total {total_bps} bps, coin creator {} bps",
    ///     global_config.coin_creator_fee_basis_points,
    /// );
    /// # Ok(()) }
    /// ```
    pub async fn fetch_fee_state(&self) -> Result<(GlobalConfig, FeeConfig)> {
        let fee_config_key = fee_config_pda();
        let accounts = self
            .rpc
            .get_multiple_accounts(&[GLOBAL_CONFIG, fee_config_key])
            .await?;

        let global_config = accounts
            .first()
            .and_then(|a| a.as_ref())
            .ok_or_else(|| anyhow!("GlobalConfig account {GLOBAL_CONFIG} not found"))?;
        let fee_config = accounts
            .get(1)
            .and_then(|a| a.as_ref())
            .ok_or_else(|| anyhow!("FeeConfig account {fee_config_key} not found"))?;

        Ok((
            GlobalConfig::from_account_data(&global_config.data)?,
            FeeConfig::from_account_data(&fee_config.data)?,
        ))
    }

    /// The fee schedule pump-amm will charge on a swap in `pool`, derived the
    /// way the program derives it.
    ///
    /// One `getMultipleAccounts` for the fee program's `FeeConfig` and the
    /// pool's base mint — the mint supply is what turns reserves into the
    /// market cap the fee tier is selected on. Pass reserves you already have
    /// from [`Self::fetch_pool_reserves`].
    pub async fn fetch_pool_fees(
        &self,
        pool: &PoolInfo,
        base_reserve: u64,
        quote_reserve: u64,
    ) -> Result<Fees> {
        if !can_quote_fees(pool) {
            anyhow::bail!(
                "pool {} is priced off the fee ladder but quoted in {}, not SOL; \
                 the fee program's schedule for those pools is not one this SDK \
                 can reproduce (observed 30-325 bps against a ladder that tops \
                 out at 125), so quoting it would under-charge the fee and \
                 produce a min_out the program rejects",
                pool.pool,
                pool.quote_mint,
            );
        }
        let fee_config_key = fee_config_pda();
        let accounts = self
            .rpc
            .get_multiple_accounts(&[fee_config_key, pool.base_mint])
            .await?;

        let fee_config = accounts
            .first()
            .and_then(|a| a.as_ref())
            .ok_or_else(|| anyhow!("FeeConfig account {fee_config_key} not found"))?;
        let fee_config = FeeConfig::from_account_data(&fee_config.data)?;

        let base_mint = accounts
            .get(1)
            .and_then(|a| a.as_ref())
            .ok_or_else(|| anyhow!("base mint account {} not found", pool.base_mint))?;
        let base_supply = mint_supply(&base_mint.data)?;

        Ok(Self::fees_from_state(
            &fee_config,
            pool,
            base_supply,
            base_reserve,
            quote_reserve,
        ))
    }

    /// Pure half of [`Self::fetch_pool_fees`], for callers that already hold
    /// the fee config and the base mint supply.
    ///
    /// Unlike [`Self::fetch_pool_fees`] this does not reject pools whose fee
    /// schedule the SDK cannot reproduce — check
    /// [`crate::math::can_quote_fees`] first.
    pub fn fees_from_state(
        fee_config: &FeeConfig,
        pool: &PoolInfo,
        base_supply: u64,
        base_reserve: u64,
        quote_reserve: u64,
    ) -> Fees {
        let is_tiered = is_tiered_fee_pool(pool);
        let (base, quote) = pool.effective_reserves(base_reserve, quote_reserve);
        // The program passes 0 for pools it does not price off the ladder,
        // and the market cap is meaningless for them anyway.
        let market_cap = if is_tiered {
            market_cap_lamports(base_supply, base, quote)
        } else {
            0
        };
        fee_config.fees_for_pool(is_tiered, market_cap, &pool.quote_mint)
    }

    /// Quote "spend exactly `sol_in` lamports, receive tokens" against live
    /// chain state, matching [`Self::build_token_buy_ixs`].
    ///
    /// Pass [`SwapQuote::min_amount_out`] as that builder's `min_tokens_out`.
    pub async fn quote_token_buy(
        &self,
        sol_in: u64,
        pool: &PoolInfo,
        slippage: f64,
    ) -> Result<SwapQuote> {
        let (pool, reserves) = self.fetch_pool_snapshot(pool).await?;
        let fees = self.fetch_pool_fees(&pool, reserves.0, reserves.1).await?;
        Ok(token_buy_quote(sol_in, reserves, &pool, fees, slippage))
    }

    /// Quote "spend exactly `tokens_in` base units, receive lamports" against
    /// live chain state, matching [`Self::build_token_sell_ixs`].
    pub async fn quote_token_sell(
        &self,
        tokens_in: u64,
        pool: &PoolInfo,
        slippage: f64,
    ) -> Result<SwapQuote> {
        let (pool, reserves) = self.fetch_pool_snapshot(pool).await?;
        let fees = self.fetch_pool_fees(&pool, reserves.0, reserves.1).await?;
        Ok(token_sell_quote(tokens_in, reserves, &pool, fees, slippage))
    }

    /// Read a pool and both its vaults together, in one RPC call so they come
    /// from the same slot, returning the current [`PoolInfo`] and the raw
    /// `(base, quote)` vault balances.
    ///
    /// Use this before pricing. [`PoolInfo::virtual_quote_reserves`] moves on
    /// every v2 trade and sweep, so it only prices correctly alongside vault
    /// balances from the same moment. Pass the result to
    /// [`PoolInfo::effective_reserves`].
    ///
    /// `pool` supplies the addresses and token programs, which do not change.
    pub async fn fetch_pool_snapshot(&self, pool: &PoolInfo) -> Result<(PoolInfo, (u64, u64))> {
        let keys = [
            pool.pool,
            pool.pool_base_token_account,
            pool.pool_quote_token_account,
        ];
        let accounts = self.rpc.get_multiple_accounts(&keys).await?;
        let account = |index: usize| {
            accounts
                .get(index)
                .and_then(|account| account.as_ref())
                .ok_or_else(|| anyhow!("account {} not found", keys[index]))
        };
        let current = PoolInfo::from_account_data(
            pool.pool,
            &account(0)?.data,
            pool.base_token_program,
            pool.quote_token_program,
        )?;
        let reserves = (
            token_account_amount(&account(1)?.data)?,
            token_account_amount(&account(2)?.data)?,
        );
        Ok((current, reserves))
    }

    /// Fetch raw base/quote reserves (in token base units) for a pool.
    ///
    /// Balances only: the quote vault includes fees waiting for a sweep, so do
    /// not read it as liquidity. To price a trade, use
    /// [`Self::fetch_pool_snapshot`].
    pub async fn fetch_pool_reserves(&self, pool: &PoolInfo) -> Result<(u64, u64)> {
        let base_reserve = self
            .rpc
            .get_token_account_balance(&pool.pool_base_token_account)
            .await?;
        let quote_reserve = self
            .rpc
            .get_token_account_balance(&pool.pool_quote_token_account)
            .await?;
        Ok((base_reserve.amount.parse()?, quote_reserve.amount.parse()?))
    }

    /// Fetch pool reserves with both UI and base-unit amounts. Retries with
    /// exponential backoff up to ~6s; returns an error if the RPC remains
    /// unavailable.
    pub async fn fetch_ui_pooled_amounts(&self, pool: &PoolInfo) -> Result<(f64, f64, (u64, u64))> {
        let mut delay = Duration::from_millis(200);

        for _ in 0..6 {
            match async {
                let base = self
                    .rpc
                    .get_token_account_balance(&pool.pool_base_token_account)
                    .await?;
                let quote = self
                    .rpc
                    .get_token_account_balance(&pool.pool_quote_token_account)
                    .await?;
                Ok::<_, anyhow::Error>((
                    base.ui_amount
                        .ok_or_else(|| anyhow!("base ui_amount None"))?,
                    quote
                        .ui_amount
                        .ok_or_else(|| anyhow!("quote ui_amount None"))?,
                    (base.amount.parse()?, quote.amount.parse()?),
                ))
            }
            .await
            {
                Ok(v) => return Ok(v),
                Err(_) => {
                    sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(3));
                }
            }
        }
        Err(anyhow!("fetch_ui_pooled_amounts failed after retries"))
    }

    /// Simulate a sell against the connected RPC. Logs the simulation result.
    ///
    /// Convenience wrapper using [`DEFAULT_SLIPPAGE`] on a fee-aware quote —
    /// the fee is subtracted before slippage, so the floor is not silently
    /// padded. For custom slippage / compute-budget, build the instructions
    /// yourself with
    /// [`Self::build_sell_ixs`] and submit them through your own simulation
    /// or send path.
    pub async fn simulate_sell(
        &self,
        pool_info: &PoolInfo,
        amount_in: u64,
        keypair: &Keypair,
    ) -> Result<()> {
        self.ensure_fee_recipients().await;
        let (pool_info, (base_reserve, quote_reserve)) =
            self.fetch_pool_snapshot(pool_info).await?;
        let pool_info = &pool_info;
        let fees = self
            .fetch_pool_fees(pool_info, base_reserve, quote_reserve)
            .await?;
        let (base, quote) = pool_info.effective_reserves(base_reserve, quote_reserve);
        let amount_out = quote_sell(amount_in, base, quote, fees, DEFAULT_SLIPPAGE).min_amount_out;
        debug!("Sell amount out: {}", amount_out);
        let mut tx = Transaction::new_with_payer(
            &self.build_sell_ixs(amount_in, amount_out, pool_info, &keypair.pubkey(), true)?,
            Some(&keypair.pubkey()),
        );
        tx.sign(&[keypair], self.rpc.get_latest_blockhash().await?);
        let result = self.rpc.simulate_transaction(&tx).await?;
        info!("Simulation result: {:?}", result);
        Ok(())
    }

    /// Simulate a buy against the connected RPC. Logs the simulation result.
    ///
    /// Convenience wrapper using [`DEFAULT_SLIPPAGE`] on a fee-aware quote —
    /// the fee is subtracted before slippage, so the floor is not silently
    /// padded. For custom slippage / compute-budget, build the instructions
    /// yourself with
    /// [`Self::build_buy_ixs`] and submit them through your own simulation
    /// or send path.
    pub async fn simulate_buy(
        &self,
        pool_info: &PoolInfo,
        amount_in: u64,
        keypair: &Keypair,
    ) -> Result<()> {
        self.ensure_fee_recipients().await;
        let (pool_info, (base_reserve, quote_reserve)) =
            self.fetch_pool_snapshot(pool_info).await?;
        let pool_info = &pool_info;
        let fees = self
            .fetch_pool_fees(pool_info, base_reserve, quote_reserve)
            .await?;
        let (base, quote) = pool_info.effective_reserves(base_reserve, quote_reserve);
        let base_amount_out =
            quote_buy_exact_quote_in(amount_in, base, quote, fees, DEFAULT_SLIPPAGE).min_amount_out;
        debug!("Buy base amount out: {}", base_amount_out);
        let mut tx = Transaction::new_with_payer(
            &self.build_buy_ixs(
                base_amount_out,
                amount_in,
                true, // track_volume
                pool_info,
                &keypair.pubkey(),
                true,
            )?,
            Some(&keypair.pubkey()),
        );
        tx.sign(&[keypair], self.rpc.get_latest_blockhash().await?);
        let result = self.rpc.simulate_transaction(&tx).await?;
        info!("Simulation result: {:?}", result);
        Ok(())
    }

    /// Create a new WSOL-quoted pool. Funds the new WSOL ATA with
    /// `quote_amount_in` lamports and seeds the pool.
    pub async fn create_wsol_pool(
        &self,
        base_amount_in: u64,
        quote_amount_in: u64,
        coin_creator: &Pubkey,
        base_mint: &Pubkey,
        payer: &Keypair,
    ) -> Result<()> {
        self.create_wsol_pool_with_options(
            0,
            base_amount_in,
            quote_amount_in,
            coin_creator,
            base_mint,
            &spl_token::ID,
            false,
            false,
            payer,
        )
        .await
    }

    /// Create a new WSOL-quoted pool with the current create-pool options.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_wsol_pool_with_options(
        &self,
        index: u16,
        base_amount_in: u64,
        quote_amount_in: u64,
        coin_creator: &Pubkey,
        base_mint: &Pubkey,
        base_token_program: &Pubkey,
        is_mayhem_mode: bool,
        is_cashback_coin: bool,
        payer: &Keypair,
    ) -> Result<()> {
        let wallet = payer.pubkey();
        let pool = calc_pool_pda_with_index(index, &wallet, base_mint, &WRAPPED_SOL_MINT).0;
        info!("Creating pool: {}", pool);

        let base_ata = spl_associated_token_account::get_associated_token_address_with_program_id(
            &wallet,
            base_mint,
            base_token_program,
        );
        let wsol_ata =
            spl_associated_token_account::get_associated_token_address(&wallet, &WRAPPED_SOL_MINT);
        let pool_base_ata =
            spl_associated_token_account::get_associated_token_address_with_program_id(
                &pool,
                base_mint,
                base_token_program,
            );
        let pool_quote_ata =
            spl_associated_token_account::get_associated_token_address(&pool, &WRAPPED_SOL_MINT);

        let wsol_ata_ix = create_associated_token_account_idempotent(
            &wallet,
            &wallet,
            &WRAPPED_SOL_MINT,
            &spl_token::ID,
        );
        let pool_base_ata_ix = create_associated_token_account_idempotent(
            &wallet,
            &pool,
            base_mint,
            base_token_program,
        );
        let pool_quote_ata_ix = create_associated_token_account_idempotent(
            &wallet,
            &pool,
            &WRAPPED_SOL_MINT,
            &spl_token::ID,
        );
        let create_ix = create_pool_instruction_with_options(
            index,
            base_amount_in,
            quote_amount_in,
            is_mayhem_mode,
            is_cashback_coin,
            &pool,
            &wallet,
            coin_creator,
            base_mint,
            &WRAPPED_SOL_MINT,
            &base_ata,
            &wsol_ata,
            &pool_base_ata,
            &pool_quote_ata,
            base_token_program,
            &spl_token::ID,
        )?;

        let instructions = vec![
            wsol_ata_ix,
            system_instruction::transfer(&wallet, &wsol_ata, quote_amount_in),
            spl_token::instruction::sync_native(&spl_token::ID, &wsol_ata)?,
            pool_base_ata_ix,
            pool_quote_ata_ix,
            create_ix,
            spl_token_close_account(&spl_token::ID, &wsol_ata, &wallet, &wallet, &[])?,
        ];

        let mut tx = Transaction::new_with_payer(&instructions, Some(&wallet));
        tx.sign(&[payer], self.rpc.get_latest_blockhash().await?);
        let result = self.rpc.send_and_confirm_transaction(&tx).await?;
        info!("create_pool tx: {}", result);
        Ok(())
    }

    /// Withdraw a fraction of LP from a WSOL-quoted pool.
    pub async fn withdraw_from_wsol_pool(
        &self,
        pool: &Pubkey,
        base_mint: &Pubkey,
        payer: &Keypair,
        lp_token_percent: f64,
        min_base_amount_out: u64,
        min_quote_amount_out: u64,
    ) -> Result<()> {
        let wallet = payer.pubkey();
        let base_ata =
            spl_associated_token_account::get_associated_token_address(&wallet, base_mint);
        let wsol_ata =
            spl_associated_token_account::get_associated_token_address(&wallet, &WRAPPED_SOL_MINT);

        let base_ata_ix =
            create_associated_token_account_idempotent(&wallet, &wallet, base_mint, &spl_token::ID);
        let wsol_ata_ix = create_associated_token_account_idempotent(
            &wallet,
            &wallet,
            &WRAPPED_SOL_MINT,
            &spl_token::ID,
        );

        let lp_mint = calc_lp_mint_pda(pool).0;
        let user_pool_token_account = calc_user_pool_token_account(&wallet, &lp_mint).0;
        let lp_balance = self
            .rpc
            .get_token_account_balance(&user_pool_token_account)
            .await?;
        let balance: u64 = lp_balance.amount.parse()?;
        if balance == 0 {
            return Err(anyhow!("Zero LP token balance"));
        }
        info!("LP token balance: {}", balance);

        let withdraw_ix = withdraw_instruction(
            pool,
            &wallet,
            base_mint,
            &base_ata,
            &wsol_ata,
            (lp_token_percent * balance as f64) as u64,
            min_base_amount_out,
            min_quote_amount_out,
        )?;

        let instructions = vec![
            base_ata_ix,
            wsol_ata_ix,
            withdraw_ix,
            spl_token_close_account(&spl_token::ID, &wsol_ata, &wallet, &wallet, &[])?,
        ];

        let mut tx = Transaction::new_with_payer(&instructions, Some(&wallet));
        tx.sign(&[payer], self.rpc.get_latest_blockhash().await?);
        let result = self.rpc.send_and_confirm_transaction(&tx).await?;
        info!("withdraw tx: {}", result);
        Ok(())
    }

    /// Submit a buy transaction (full send-and-confirm).
    ///
    /// Convenience wrapper using [`DEFAULT_SLIPPAGE`] on a fee-aware quote,
    /// **1,000,000 CU limit**, and
    /// **100,000 micro-lamport CU price**. For custom values, compose your
    /// own transaction from [`Self::build_buy_ixs`] plus your own
    /// `ComputeBudgetInstruction`s.
    pub async fn buy(&self, amount_in: u64, pool_info: &PoolInfo, payer: &Keypair) -> Result<()> {
        self.ensure_fee_recipients().await;
        let (pool_info, (base_reserve, quote_reserve)) =
            self.fetch_pool_snapshot(pool_info).await?;
        let pool_info = &pool_info;
        let fees = self
            .fetch_pool_fees(pool_info, base_reserve, quote_reserve)
            .await?;
        let (base, quote) = pool_info.effective_reserves(base_reserve, quote_reserve);
        let amount_out =
            quote_buy_exact_quote_in(amount_in, base, quote, fees, DEFAULT_SLIPPAGE).min_amount_out;
        debug!("Buying amount out: {}", amount_out);

        let mut instructions: Vec<Instruction> = vec![
            ComputeBudgetInstruction::set_compute_unit_limit(1_000_000),
            ComputeBudgetInstruction::set_compute_unit_price(100_000),
        ];
        instructions.extend(self.build_buy_ixs(
            amount_out,
            amount_in,
            true, // track_volume
            pool_info,
            &payer.pubkey(),
            false,
        )?);

        let mut tx = Transaction::new_with_payer(&instructions, Some(&payer.pubkey()));
        tx.sign(&[payer], self.rpc.get_latest_blockhash().await?);
        let result = self.rpc.send_and_confirm_transaction(&tx).await?;
        info!("Buy tx: {}", result);
        Ok(())
    }

    /// Submit a `buy_exact_quote_in` transaction (full send-and-confirm).
    ///
    /// "Spend exactly `spendable_quote_in` of quote (e.g. SOL), accept any
    /// base amount ≥ `min_base_amount_out`." Convenience wrapper using
    /// **1,000,000 CU limit** and **100,000 micro-lamport CU price**, with
    /// `track_volume = true` so the trade counts toward cashback. For custom
    /// values, compose via [`Self::build_buy_exact_quote_in_ixs`].
    pub async fn buy_exact_quote_in(
        &self,
        spendable_quote_in: u64,
        min_base_amount_out: u64,
        pool_info: &PoolInfo,
        payer: &Keypair,
    ) -> Result<()> {
        self.ensure_fee_recipients().await;
        debug!(
            "buy_exact_quote_in: spend={} min_out={}",
            spendable_quote_in, min_base_amount_out
        );
        let mut instructions: Vec<Instruction> = vec![
            ComputeBudgetInstruction::set_compute_unit_limit(1_000_000),
            ComputeBudgetInstruction::set_compute_unit_price(100_000),
        ];
        instructions.extend(self.build_buy_exact_quote_in_ixs(
            spendable_quote_in,
            min_base_amount_out,
            true, // track_volume
            pool_info,
            &payer.pubkey(),
            false,
        )?);
        let mut tx = Transaction::new_with_payer(&instructions, Some(&payer.pubkey()));
        tx.sign(&[payer], self.rpc.get_latest_blockhash().await?);
        let result = self.rpc.send_and_confirm_transaction(&tx).await?;
        info!("buy_exact_quote_in tx: {}", result);
        Ok(())
    }

    /// Simulate a `buy_exact_quote_in` against the connected RPC.
    ///
    /// Uses `track_volume = true` to match real on-chain behavior; pass a
    /// `min_base_amount_out` of 0 to ignore slippage in simulation.
    pub async fn simulate_buy_exact_quote_in(
        &self,
        spendable_quote_in: u64,
        min_base_amount_out: u64,
        pool_info: &PoolInfo,
        keypair: &Keypair,
    ) -> Result<()> {
        self.ensure_fee_recipients().await;
        let mut tx = Transaction::new_with_payer(
            &self.build_buy_exact_quote_in_ixs(
                spendable_quote_in,
                min_base_amount_out,
                true,
                pool_info,
                &keypair.pubkey(),
                true,
            )?,
            Some(&keypair.pubkey()),
        );
        tx.sign(&[keypair], self.rpc.get_latest_blockhash().await?);
        let result = self.rpc.simulate_transaction(&tx).await?;
        info!("Simulation result: {:?}", result);
        Ok(())
    }

    /// Claim accrued cashback for `payer`. The user's
    /// `user_volume_accumulator` and its quote-mint ATA must already exist
    /// (they're created by the buy / buy_exact_quote_in flow when
    /// `track_volume = true`).
    pub async fn claim_cashback(
        &self,
        quote_mint: &Pubkey,
        quote_token_program: &Pubkey,
        payer: &Keypair,
    ) -> Result<()> {
        let ix = make_claim_cashback_instruction(&payer.pubkey(), quote_mint, quote_token_program)?;
        let mut tx = Transaction::new_with_payer(&[ix], Some(&payer.pubkey()));
        tx.sign(&[payer], self.rpc.get_latest_blockhash().await?);
        let result = self.rpc.send_and_confirm_transaction(&tx).await?;
        info!("claim_cashback tx: {}", result);
        Ok(())
    }

    /// Build a `claim_token_incentives` instruction set for `user`.
    ///
    /// The user's incentive-token ATA is created idempotently when
    /// `create_user_ata` is true. The global incentive token account is owned
    /// by `GLOBAL_VOLUME_ACCUMULATOR` and must already be funded by the
    /// protocol.
    pub fn build_claim_token_incentives_ixs(
        &self,
        user: &Pubkey,
        payer: &Pubkey,
        mint: &Pubkey,
        token_program: &Pubkey,
        create_user_ata: bool,
    ) -> Result<Vec<Instruction>> {
        let mut instructions = Vec::new();
        let user_token_account =
            spl_associated_token_account::get_associated_token_address_with_program_id(
                user,
                mint,
                token_program,
            );
        if create_user_ata {
            instructions.push(create_associated_token_account_idempotent(
                payer,
                user,
                mint,
                token_program,
            ));
        }
        let global_incentive_token_account =
            spl_associated_token_account::get_associated_token_address_with_program_id(
                &GLOBAL_VOLUME_ACCUMULATOR,
                mint,
                token_program,
            );
        instructions.push(make_claim_token_incentives_instruction(
            user,
            payer,
            mint,
            token_program,
            &user_token_account,
            &global_incentive_token_account,
        )?);
        Ok(instructions)
    }

    /// Build a `collect_coin_creator_fee` instruction set. Creates the coin
    /// creator's quote-token ATA idempotently when requested.
    ///
    /// This is the single-creator route. A coin whose fees are split has no
    /// vault to collect from — pump-amm rejects the instruction with
    /// `CreatorVaultMigratedToSharingConfig` — so route those through
    /// [`Self::build_creator_fee_withdraw_ixs`] instead.
    /// [`PoolInfo::fee_sharing_config`] tells the two apart.
    ///
    /// This collects what is already in the vault. Fees that v2 trades kept in
    /// a pool get there only through a sweep, so prefer
    /// [`Self::build_collect_pool_creator_fee_ixs`], which adds one.
    pub fn build_collect_coin_creator_fee_ixs(
        &self,
        coin_creator: &Pubkey,
        payer: &Pubkey,
        quote_mint: &Pubkey,
        quote_token_program: &Pubkey,
        create_coin_creator_ata: bool,
    ) -> Result<Vec<Instruction>> {
        let mut instructions = Vec::new();
        let coin_creator_token_account =
            spl_associated_token_account::get_associated_token_address_with_program_id(
                coin_creator,
                quote_mint,
                quote_token_program,
            );
        if create_coin_creator_ata {
            instructions.push(create_associated_token_account_idempotent(
                payer,
                coin_creator,
                quote_mint,
                quote_token_program,
            ));
        }
        instructions.push(make_collect_coin_creator_fee_instruction(
            coin_creator,
            quote_mint,
            quote_token_program,
            &coin_creator_token_account,
        )?);
        Ok(instructions)
    }

    /// [`Self::build_collect_coin_creator_fee_ixs`] for one pool, preceded by a
    /// sweep of that pool's waiting creator fee.
    ///
    /// The vault is shared by all of a creator's pools, but the sweep is per
    /// pool, so a creator with several pools needs one sweep for each of them.
    ///
    /// Errors for a fee-sharing pool, which pump-amm does not let collect. Use
    /// [`Self::build_creator_fee_withdraw_ixs`] for those.
    pub fn build_collect_pool_creator_fee_ixs(
        &self,
        pool: &PoolInfo,
        payer: &Pubkey,
        create_coin_creator_ata: bool,
    ) -> Result<Vec<Instruction>> {
        if pool.fee_sharing_config().is_some() {
            anyhow::bail!(
                "pool {} pays creator fees through a SharingConfig, which pump-amm rejects \
                 here; use build_creator_fee_withdraw_ixs",
                pool.pool
            );
        }
        let mut instructions = vec![sweep_pool_creator_fee_instruction(payer, pool)?];
        instructions.extend(self.build_collect_coin_creator_fee_ixs(
            &pool.coin_creator,
            payer,
            &pool.quote_mint,
            &pool.quote_token_program,
            create_coin_creator_ata,
        )?);
        Ok(instructions)
    }

    /// Build an `extend_account` instruction for older pool accounts.
    pub fn build_extend_account_ix(&self, account: &Pubkey, user: &Pubkey) -> Result<Instruction> {
        make_extend_account_instruction(account, user)
    }

    /// Build an `init_user_volume_accumulator` instruction.
    pub fn build_init_user_volume_accumulator_ix(
        &self,
        payer: &Pubkey,
        user: &Pubkey,
    ) -> Result<Instruction> {
        make_init_user_volume_accumulator_instruction(payer, user)
    }

    /// Build a `sync_user_volume_accumulator` instruction.
    pub fn build_sync_user_volume_accumulator_ix(&self, user: &Pubkey) -> Result<Instruction> {
        make_sync_user_volume_accumulator_instruction(user)
    }

    /// Build a `close_user_volume_accumulator` instruction.
    pub fn build_close_user_volume_accumulator_ix(&self, user: &Pubkey) -> Result<Instruction> {
        make_close_user_volume_accumulator_instruction(user)
    }

    /// Deposit liquidity into a pool, minting `lp_token_amount_out` LP
    /// tokens. The caller's base, quote, and pool-LP ATAs are created
    /// idempotently before the deposit instruction.
    ///
    /// Convenience wrapper for WSOL-quoted pools — for other quote mints
    /// compose via [`make_deposit_instruction`].
    #[allow(clippy::too_many_arguments)]
    pub async fn deposit_into_wsol_pool(
        &self,
        pool_info: &PoolInfo,
        payer: &Keypair,
        lp_token_amount_out: u64,
        max_base_amount_in: u64,
        max_quote_amount_in: u64,
    ) -> Result<()> {
        let wallet = payer.pubkey();
        let base_ata = spl_associated_token_account::get_associated_token_address_with_program_id(
            &wallet,
            &pool_info.base_mint,
            &pool_info.base_token_program,
        );
        let wsol_ata =
            spl_associated_token_account::get_associated_token_address(&wallet, &WRAPPED_SOL_MINT);
        let user_lp_ata = calc_user_pool_token_account(&wallet, &pool_info.lp_mint).0;

        let base_ata_ix = create_associated_token_account_idempotent(
            &wallet,
            &wallet,
            &pool_info.base_mint,
            &pool_info.base_token_program,
        );
        let wsol_ata_ix = create_associated_token_account_idempotent(
            &wallet,
            &wallet,
            &WRAPPED_SOL_MINT,
            &spl_token::ID,
        );
        let lp_ata_ix = create_associated_token_account_idempotent(
            &wallet,
            &wallet,
            &pool_info.lp_mint,
            &spl_token_2022::ID,
        );

        let deposit_ix = make_deposit_instruction(
            lp_token_amount_out,
            max_base_amount_in,
            max_quote_amount_in,
            pool_info,
            &wallet,
            &base_ata,
            &wsol_ata,
            &user_lp_ata,
        )?;

        let mut instructions = Vec::new();
        if let Some(ix) = Self::maybe_extend_pool_ix(pool_info, &wallet)? {
            instructions.push(ix);
        }
        instructions.extend(vec![
            base_ata_ix,
            wsol_ata_ix,
            system_instruction::transfer(&wallet, &wsol_ata, max_quote_amount_in),
            spl_token::instruction::sync_native(&spl_token::ID, &wsol_ata)?,
            lp_ata_ix,
            deposit_ix,
            spl_token_close_account(&spl_token::ID, &wsol_ata, &wallet, &wallet, &[])?,
        ]);

        let mut tx = Transaction::new_with_payer(&instructions, Some(&wallet));
        tx.sign(&[payer], self.rpc.get_latest_blockhash().await?);
        let result = self.rpc.send_and_confirm_transaction(&tx).await?;
        info!("deposit tx: {}", result);
        Ok(())
    }

    /// Submit a sell transaction (full send-and-confirm).
    ///
    /// Convenience wrapper using [`DEFAULT_SLIPPAGE`] on a fee-aware quote,
    /// **1,000,000 CU limit**, and
    /// **100,000 micro-lamport CU price**. For custom values, compose your
    /// own transaction from [`Self::build_sell_ixs`] plus your own
    /// `ComputeBudgetInstruction`s.
    pub async fn sell(&self, amount_in: u64, pool_info: &PoolInfo, payer: &Keypair) -> Result<()> {
        self.ensure_fee_recipients().await;
        let (pool_info, (base_reserve, quote_reserve)) =
            self.fetch_pool_snapshot(pool_info).await?;
        let pool_info = &pool_info;
        let fees = self
            .fetch_pool_fees(pool_info, base_reserve, quote_reserve)
            .await?;
        let (base, quote) = pool_info.effective_reserves(base_reserve, quote_reserve);
        let amount_out = quote_sell(amount_in, base, quote, fees, DEFAULT_SLIPPAGE).min_amount_out;
        debug!("Sell amount out: {}", amount_out);

        let mut instructions: Vec<Instruction> = vec![
            ComputeBudgetInstruction::set_compute_unit_limit(1_000_000),
            ComputeBudgetInstruction::set_compute_unit_price(100_000),
        ];
        instructions.extend(self.build_sell_ixs(
            amount_in,
            amount_out,
            pool_info,
            &payer.pubkey(),
            true,
        )?);

        let mut tx = Transaction::new_with_payer(&instructions, Some(&payer.pubkey()));
        tx.sign(&[payer], self.rpc.get_latest_blockhash().await?);
        let result = self.rpc.send_and_confirm_transaction(&tx).await?;
        info!("Sell tx: {}", result);
        Ok(())
    }

    /// Withdraw a fee-sharing coin's accrued creator fees: sweep what v2 trades
    /// kept, move the pump-amm coin-creator vault into pump.fun's creator vault,
    /// then pay the coin's shareholders out of it.
    ///
    /// `admin` only signs and pays — the flow is permissionless, and the
    /// shareholders are whoever the coin's
    /// [`SharingConfig`] lists, not the signer.
    ///
    /// Convenience wrapper using **500,000 CU limit** and **50,000
    /// micro-lamport CU price**. For custom values, compose your own
    /// transaction from [`Self::build_creator_fee_withdraw_ixs`].
    pub async fn withdraw_creator_fees(&self, admin: &Keypair, token_mint: &Pubkey) -> Result<()> {
        info!("Withdrawing creator fees for mint {token_mint}");
        let mut instructions: Vec<Instruction> = vec![
            ComputeBudgetInstruction::set_compute_unit_limit(500_000),
            ComputeBudgetInstruction::set_compute_unit_price(50_000),
        ];
        instructions.extend(
            self.build_creator_fee_withdraw_ixs(&admin.pubkey(), token_mint)
                .await?,
        );
        let mut tx = Transaction::new_with_payer(&instructions, Some(&admin.pubkey()));
        tx.sign(&[admin], self.rpc.get_latest_blockhash().await?);
        let result = self.rpc.send_and_confirm_transaction(&tx).await?;
        info!("withdraw_creator_fees tx: {}", result);
        Ok(())
    }

    /// Compose the WSOL creator-fee payout for a fee-sharing coin: the sweeps
    /// from [`Self::build_creator_fee_sweep_ixs`], then
    /// `transfer_creator_fees_to_pump` and `distribute_creator_fees`.
    ///
    /// `payer` signs and funds the sweeps, and must be the transaction's fee
    /// payer. Keep these together in one transaction: pump.fun rejects the
    /// payout with `CreatorFeesNotSwept` if a trade leaves a fee on the curve
    /// after a sweep in an earlier one.
    ///
    /// Fetches the coin's [`SharingConfig`] to
    /// fill in the shareholder accounts, which
    /// `distribute_creator_fees` requires verbatim and in order. Errors when
    /// the coin has no config — a coin whose fees go to a single creator
    /// collects them with [`Self::build_collect_pool_creator_fee_ixs`]
    /// instead — and when the config is not
    /// [`Active`](crate::state::ConfigStatus::Active), which the program
    /// rejects with `SharingConfigNotActive`.
    ///
    /// The last two no-op or fail on an empty vault: the transfer skips a
    /// balance below the token-account rent minimum, and the payout requires
    /// the vault to hold at least pump.fun's minimum distributable amount.
    ///
    /// For a non-WSOL quote mint use [`Self::build_creator_fee_withdraw_ixs_v2`].
    pub async fn build_creator_fee_withdraw_ixs(
        &self,
        payer: &Pubkey,
        token_mint: &Pubkey,
    ) -> Result<Vec<Instruction>> {
        let shareholders = self.active_shareholders(token_mint).await?;
        let mut instructions = self
            .build_creator_fee_sweep_ixs(payer, token_mint, &WRAPPED_SOL_MINT, &spl_token::ID)
            .await?;
        instructions.push(transfer_creator_fees_to_pump_instruction(
            &sharing_config_pda(token_mint),
        )?);
        instructions.push(distribute_creator_fees_instruction(
            token_mint,
            &shareholders,
        )?);
        Ok(instructions)
    }

    /// Sweep a fee-sharing coin's waiting creator fees into its vaults.
    ///
    /// A coin still on its curve gets a curve sweep. A graduated coin gets a
    /// pool sweep, plus a curve sweep only if a fee is left on the curve.
    ///
    /// Sweeps that new trades could make necessary always run, even with
    /// nothing waiting now, because a read could be outdated by the time the
    /// transaction lands. The curve of a graduated coin takes no more trades, so
    /// skipping its sweep is safe, and it saves the space a full payout needs.
    ///
    /// A payout to 10 shareholders with both sweeps exceeds the transaction
    /// size limit. Send these in their own transaction first; a graduated coin's
    /// curve cannot gain a fee before the payout lands.
    pub async fn build_creator_fee_sweep_ixs(
        &self,
        payer: &Pubkey,
        token_mint: &Pubkey,
        quote_mint: &Pubkey,
        quote_token_program: &Pubkey,
    ) -> Result<Vec<Instruction>> {
        let pool = canonical_pool_pda(token_mint, quote_mint);
        let accounts = self
            .rpc
            .get_multiple_accounts(&[bonding_curve_pda(token_mint), pool])
            .await?;
        let curve_fee = match &accounts[0] {
            Some(curve) => bonding_curve_creator_fee(&curve.data)?,
            None => 0,
        };
        let graduated_pool = accounts[1].as_ref();

        let mut instructions = Vec::new();
        if graduated_pool.is_none() || curve_fee > 0 {
            instructions.push(sweep_bonding_curve_creator_fee_instruction(
                payer,
                token_mint,
                &sharing_config_pda(token_mint),
                quote_mint,
                quote_token_program,
            )?);
        }
        if let Some(account) = graduated_pool {
            // The sweep reads only the quote side, so the base token program
            // given here does not reach the instruction.
            let pool = PoolInfo::from_account_data(
                pool,
                &account.data,
                *quote_token_program,
                *quote_token_program,
            )?;
            instructions.push(sweep_pool_creator_fee_instruction(payer, &pool)?);
        }
        Ok(instructions)
    }

    /// [`Self::build_creator_fee_withdraw_ixs`] for a coin quoted in something
    /// other than WSOL, using the `_v2` form of both instructions.
    ///
    /// `payer` signs both and funds any account they have to create: the pump
    /// creator vault's quote ATA, and — when `initialize_shareholder_atas` is
    /// set — a shareholder's missing quote ATA. With that flag off, a
    /// shareholder without a quote ATA fails the payout.
    pub async fn build_creator_fee_withdraw_ixs_v2(
        &self,
        payer: &Pubkey,
        token_mint: &Pubkey,
        quote_mint: &Pubkey,
        quote_token_program: &Pubkey,
        initialize_shareholder_atas: bool,
    ) -> Result<Vec<Instruction>> {
        let shareholders = self.active_shareholders(token_mint).await?;
        let mut instructions = self
            .build_creator_fee_sweep_ixs(payer, token_mint, quote_mint, quote_token_program)
            .await?;
        instructions.push(transfer_creator_fees_to_pump_v2_instruction(
            payer,
            &sharing_config_pda(token_mint),
            quote_mint,
            quote_token_program,
        )?);
        instructions.push(distribute_creator_fees_v2_instruction(
            payer,
            token_mint,
            quote_mint,
            quote_token_program,
            initialize_shareholder_atas,
            &shareholders,
        )?);
        Ok(instructions)
    }

    /// Shareholder addresses of `token_mint`'s sharing config, in stored
    /// order, rejecting a coin that has no config or whose config is paused.
    async fn active_shareholders(&self, token_mint: &Pubkey) -> Result<Vec<Pubkey>> {
        let config = self
            .fetch_sharing_config(token_mint)
            .await?
            .ok_or_else(|| {
                anyhow!(
                    "{token_mint} has no SharingConfig at {}; its creator fees are not split, \
                     collect them with build_collect_pool_creator_fee_ixs",
                    sharing_config_pda(token_mint)
                )
            })?;
        if !config.is_active() {
            anyhow::bail!(
                "SharingConfig for {token_mint} is {:?}; pump.fun rejects a payout from it",
                config.status
            );
        }
        Ok(config
            .shareholders
            .iter()
            .map(|holder| holder.address)
            .collect())
    }

    fn maybe_extend_pool_ix(pool_info: &PoolInfo, payer: &Pubkey) -> Result<Option<Instruction>> {
        if pool_info.pool_account_data_len < POOL_ACCOUNT_NEW_SIZE {
            Ok(Some(make_extend_account_instruction(
                &pool_info.pool,
                payer,
            )?))
        } else {
            Ok(None)
        }
    }

    /// Build the instruction sequence for a buy (exact-base-out): a fresh
    /// seed-derived WSOL account, optional ATA creation for the base mint,
    /// the buy ix, and a close of the WSOL account back to lamports.
    ///
    /// `track_volume = true` makes the trade count toward the caller's
    /// cashback accumulator — set `false` only if you explicitly don't want
    /// it tracked.
    pub fn build_buy_ixs(
        &self,
        base_amount_out: u64,
        max_quote_amount_in: u64,
        track_volume: bool,
        pool_info: &PoolInfo,
        payer: &Pubkey,
        create_ata: bool,
    ) -> Result<Vec<Instruction>> {
        let mut instructions: Vec<Instruction> = Vec::new();
        if let Some(ix) = Self::maybe_extend_pool_ix(pool_info, payer)? {
            instructions.push(ix);
        }
        let (wsol_acc, seed) = gen_pubkey_with_seed(payer)?;
        let span = spl_token::state::Account::LEN;
        let min_rent_exempt = Rent::default().minimum_balance(span);

        let token_mint = pool_info.token_mint();
        let token_program = pool_info.token_program();
        // Buy spends quote: fund the WSOL account only when WSOL IS the quote
        // side; on SOL-base pools the quote spent is the token (from its ATA)
        // and the WSOL account just receives the base out.
        let wsol_lamports = if pool_info.sol_is_base() {
            min_rent_exempt
        } else {
            min_rent_exempt + max_quote_amount_in
        };
        instructions.extend(vec![
            system_instruction::create_account_with_seed(
                payer,
                &wsol_acc,
                payer,
                &seed,
                wsol_lamports,
                span as u64,
                &spl_token::ID,
            ),
            initialize_account(&spl_token::ID, &wsol_acc, &WRAPPED_SOL_MINT, payer)?,
        ]);

        let (ata_acc, ata_acc_inst) = create_ata_token_or_not_with_program(
            payer,
            &token_mint,
            payer,
            &token_program,
            create_ata,
        );
        if let Some(ata_inst) = ata_acc_inst {
            instructions.push(ata_inst);
        }

        // The ix account list is positional over (base, quote).
        let (user_base_acc, user_quote_acc) = if pool_info.sol_is_base() {
            (&wsol_acc, &ata_acc)
        } else {
            (&ata_acc, &wsol_acc)
        };
        instructions.push(make_buy_instruction(
            base_amount_out,
            max_quote_amount_in,
            track_volume,
            pool_info,
            payer,
            user_base_acc,
            user_quote_acc,
        )?);
        instructions.push(spl_token_close_account(
            &spl_token::ID,
            &wsol_acc,
            payer,
            payer,
            &[],
        )?);
        Ok(instructions)
    }

    /// Build the instruction sequence for a `buy_exact_quote_in` (exact-quote-in):
    /// fresh WSOL account funded with `spendable_quote_in`, optional base-mint
    /// ATA creation, the buy ix, and a close of the WSOL account. Most trader
    /// bots want this entry point — "spend exactly N quote, accept ≥ min base".
    pub fn build_buy_exact_quote_in_ixs(
        &self,
        spendable_quote_in: u64,
        min_base_amount_out: u64,
        track_volume: bool,
        pool_info: &PoolInfo,
        payer: &Pubkey,
        create_ata: bool,
    ) -> Result<Vec<Instruction>> {
        let mut instructions: Vec<Instruction> = Vec::new();
        if let Some(ix) = Self::maybe_extend_pool_ix(pool_info, payer)? {
            instructions.push(ix);
        }
        let (wsol_acc, seed) = gen_pubkey_with_seed(payer)?;
        let span = spl_token::state::Account::LEN;
        let min_rent_exempt = Rent::default().minimum_balance(span);

        let token_mint = pool_info.token_mint();
        let token_program = pool_info.token_program();
        // Quote is what's spent: fund WSOL only when WSOL is the quote side.
        let wsol_lamports = if pool_info.sol_is_base() {
            min_rent_exempt
        } else {
            min_rent_exempt + spendable_quote_in
        };
        instructions.extend(vec![
            system_instruction::create_account_with_seed(
                payer,
                &wsol_acc,
                payer,
                &seed,
                wsol_lamports,
                span as u64,
                &spl_token::ID,
            ),
            initialize_account(&spl_token::ID, &wsol_acc, &WRAPPED_SOL_MINT, payer)?,
        ]);

        let (ata_acc, ata_acc_inst) = create_ata_token_or_not_with_program(
            payer,
            &token_mint,
            payer,
            &token_program,
            create_ata,
        );
        if let Some(ata_inst) = ata_acc_inst {
            instructions.push(ata_inst);
        }

        let (user_base_acc, user_quote_acc) = if pool_info.sol_is_base() {
            (&wsol_acc, &ata_acc)
        } else {
            (&ata_acc, &wsol_acc)
        };
        instructions.push(make_buy_exact_quote_in_instruction(
            spendable_quote_in,
            min_base_amount_out,
            track_volume,
            pool_info,
            payer,
            user_base_acc,
            user_quote_acc,
        )?);
        instructions.push(spl_token_close_account(
            &spl_token::ID,
            &wsol_acc,
            payer,
            payer,
            &[],
        )?);
        Ok(instructions)
    }

    /// Build the instruction sequence for a sell: a fresh seed-derived WSOL
    /// account, the sell ix, a close of the WSOL account, and optionally a
    /// close of the user's base ATA when emptying a position.
    pub fn build_sell_ixs(
        &self,
        base_amount_in: u64,
        min_quote_amount_out: u64,
        pool_info: &PoolInfo,
        payer: &Pubkey,
        close_spl_acc: bool,
    ) -> Result<Vec<Instruction>> {
        let mut instructions: Vec<Instruction> = Vec::new();
        if let Some(ix) = Self::maybe_extend_pool_ix(pool_info, payer)? {
            instructions.push(ix);
        }
        let (wsol_acc, seed) = gen_pubkey_with_seed(payer)?;
        let span = spl_token::state::Account::LEN;
        let min_rent_exempt = Rent::default().minimum_balance(span);

        let token_mint = pool_info.token_mint();
        let token_program = pool_info.token_program();
        // Sell spends base: on SOL-base pools the SOL being sold must be
        // wrapped into the fresh WSOL account; otherwise it only receives.
        let wsol_lamports = if pool_info.sol_is_base() {
            min_rent_exempt + base_amount_in
        } else {
            min_rent_exempt
        };
        instructions.extend(vec![
            system_instruction::create_account_with_seed(
                payer,
                &wsol_acc,
                payer,
                &seed,
                wsol_lamports,
                span as u64,
                &spl_token::ID,
            ),
            initialize_account(&spl_token::ID, &wsol_acc, &WRAPPED_SOL_MINT, payer)?,
        ]);

        let token_ata_in =
            spl_associated_token_account::get_associated_token_address_with_program_id(
                payer,
                &token_mint,
                &token_program,
            );

        let (user_base_acc, user_quote_acc) = if pool_info.sol_is_base() {
            (&wsol_acc, &token_ata_in)
        } else {
            (&token_ata_in, &wsol_acc)
        };
        instructions.push(make_sell_instruction(
            base_amount_in,
            min_quote_amount_out,
            pool_info,
            payer,
            user_base_acc,
            user_quote_acc,
        )?);
        instructions.push(spl_token_close_account(
            &spl_token::ID,
            &wsol_acc,
            payer,
            payer,
            &[],
        )?);
        if close_spl_acc {
            instructions.push(spl_token_close_account(
                &token_program,
                &token_ata_in,
                payer,
                payer,
                &[],
            )?);
        }
        Ok(instructions)
    }

    /// Build the instruction sequence to **buy the traded token with SOL**,
    /// regardless of pool orientation ("spend exactly `sol_in` lamports,
    /// receive ≥ `min_tokens_out`"):
    /// - token-base pool (direct-launch style): pump-amm `buy_exact_quote_in`
    /// - SOL-base pool (pump.fun-graduation style): pump-amm `sell`
    ///
    /// Sequence: optional pool extend, fresh seeded WSOL account funded with
    /// `sol_in`, idempotent token-ATA create (when `create_ata`), the swap ix,
    /// WSOL account close.
    pub fn build_token_buy_ixs(
        &self,
        sol_in: u64,
        min_tokens_out: u64,
        track_volume: bool,
        pool_info: &PoolInfo,
        payer: &Pubkey,
        create_ata: bool,
    ) -> Result<Vec<Instruction>> {
        let mut instructions: Vec<Instruction> = Vec::new();
        if let Some(ix) = Self::maybe_extend_pool_ix(pool_info, payer)? {
            instructions.push(ix);
        }
        let (wsol_acc, seed) = gen_pubkey_with_seed(payer)?;
        let span = spl_token::state::Account::LEN;
        let min_rent_exempt = Rent::default().minimum_balance(span);
        instructions.extend(vec![
            system_instruction::create_account_with_seed(
                payer,
                &wsol_acc,
                payer,
                &seed,
                min_rent_exempt + sol_in,
                span as u64,
                &spl_token::ID,
            ),
            initialize_account(&spl_token::ID, &wsol_acc, &WRAPPED_SOL_MINT, payer)?,
        ]);
        let (token_ata, ata_ix) = create_ata_token_or_not_with_program(
            payer,
            &pool_info.token_mint(),
            payer,
            &pool_info.token_program(),
            create_ata,
        );
        if let Some(ix) = ata_ix {
            instructions.push(ix);
        }
        let swap_ix = if pool_info.sol_is_base() {
            // Selling base (SOL) for quote (token): exact SOL in, min tokens out.
            make_sell_instruction(
                sol_in,
                min_tokens_out,
                pool_info,
                payer,
                &wsol_acc,
                &token_ata,
            )?
        } else {
            // Buying base (token) with exact quote (SOL) in.
            make_buy_exact_quote_in_instruction(
                sol_in,
                min_tokens_out,
                track_volume,
                pool_info,
                payer,
                &token_ata,
                &wsol_acc,
            )?
        };
        instructions.push(swap_ix);
        instructions.push(spl_token_close_account(
            &spl_token::ID,
            &wsol_acc,
            payer,
            payer,
            &[],
        )?);
        Ok(instructions)
    }

    /// Build the instruction sequence to **sell the traded token for SOL**,
    /// regardless of pool orientation ("spend exactly `tokens_in`, receive
    /// ≥ `min_sol_out` lamports"):
    /// - token-base pool: pump-amm `sell`
    /// - SOL-base pool: pump-amm `buy_exact_quote_in`
    ///
    /// Sequence: optional pool extend, fresh rent-only seeded WSOL account
    /// (SOL receiver), the swap ix, WSOL close (unwraps proceeds), optional
    /// token-ATA close when emptying the position.
    pub fn build_token_sell_ixs(
        &self,
        tokens_in: u64,
        min_sol_out: u64,
        pool_info: &PoolInfo,
        payer: &Pubkey,
        close_token_ata: bool,
    ) -> Result<Vec<Instruction>> {
        let mut instructions: Vec<Instruction> = Vec::new();
        if let Some(ix) = Self::maybe_extend_pool_ix(pool_info, payer)? {
            instructions.push(ix);
        }
        let (wsol_acc, seed) = gen_pubkey_with_seed(payer)?;
        let span = spl_token::state::Account::LEN;
        let min_rent_exempt = Rent::default().minimum_balance(span);
        instructions.extend(vec![
            system_instruction::create_account_with_seed(
                payer,
                &wsol_acc,
                payer,
                &seed,
                min_rent_exempt,
                span as u64,
                &spl_token::ID,
            ),
            initialize_account(&spl_token::ID, &wsol_acc, &WRAPPED_SOL_MINT, payer)?,
        ]);
        let token_ata = spl_associated_token_account::get_associated_token_address_with_program_id(
            payer,
            &pool_info.token_mint(),
            &pool_info.token_program(),
        );
        let swap_ix = if pool_info.sol_is_base() {
            // Buying base (SOL) with exact quote (tokens) in.
            make_buy_exact_quote_in_instruction(
                tokens_in,
                min_sol_out,
                false,
                pool_info,
                payer,
                &wsol_acc,
                &token_ata,
            )?
        } else {
            // Selling base (tokens) for quote (SOL): exact tokens in.
            make_sell_instruction(
                tokens_in,
                min_sol_out,
                pool_info,
                payer,
                &token_ata,
                &wsol_acc,
            )?
        };
        instructions.push(swap_ix);
        instructions.push(spl_token_close_account(
            &spl_token::ID,
            &wsol_acc,
            payer,
            payer,
            &[],
        )?);
        if close_token_ata {
            instructions.push(spl_token_close_account(
                &pool_info.token_program(),
                &token_ata,
                payer,
                payer,
                &[],
            )?);
        }
        Ok(instructions)
    }
}

/// Read the SPL-Token balance for `(owner, mint)` under `token_program`.
///
/// Returns:
/// - `Ok(Some(amount))` when the ATA exists and the balance was read.
/// - `Ok(None)` when the ATA does not exist on chain.
/// - `Err(_)` when the RPC call fails (network error, malformed response,
///   non-numeric amount, etc.) so callers can distinguish "no balance" from
///   "I couldn't reach the RPC".
pub async fn get_token_balance(
    rpc: &RpcClient,
    pubkey: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> Result<Option<u64>> {
    let token_account = spl_associated_token_account::get_associated_token_address_with_program_id(
        pubkey,
        mint,
        token_program,
    );
    match rpc.get_token_account_balance(&token_account).await {
        Ok(balance) => Ok(Some(balance.amount.parse()?)),
        Err(solana_client::client_error::ClientError { ref kind, .. })
            if matches!(
                **kind,
                solana_client::client_error::ClientErrorKind::RpcError(
                    solana_client::rpc_request::RpcError::ForUser(ref msg),
                ) if msg.contains("AccountNotFound") || msg.contains("could not find account")
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

/// The `amount` of an SPL token account, at the same offset under Token and
/// Token-2022.
fn token_account_amount(data: &[u8]) -> Result<u64> {
    data.get(64..72)
        .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
        .map(u64::from_le_bytes)
        .ok_or_else(|| anyhow!("token account too short: {} bytes", data.len()))
}

/// Supply field of an SPL Token / Token-2022 mint account.
///
/// Both layouts share the same first 82 bytes, so the offset holds for
/// Token-2022 mints with extensions appended.
fn mint_supply(data: &[u8]) -> Result<u64> {
    data.get(36..44)
        .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
        .map(u64::from_le_bytes)
        .ok_or_else(|| anyhow!("mint account too short: {} bytes", data.len()))
}

#[cfg(test)]
mod orientation_tests {
    use super::*;
    use crate::instruction::BuyExactQuoteInInstruction;
    use solana_sdk::pubkey::Pubkey;

    fn pool_info(sol_is_base: bool) -> PoolInfo {
        let token = Pubkey::new_unique();
        let (base_mint, quote_mint) = if sol_is_base {
            (WRAPPED_SOL_MINT, token)
        } else {
            (token, WRAPPED_SOL_MINT)
        };
        PoolInfo {
            pool: Pubkey::new_unique(),
            // Current-layout pool: no `extend_account` is prepended, so the
            // sole pump-amm instruction in each built sequence is the swap.
            pool_account_data_len: POOL_ACCOUNT_NEW_SIZE,
            base_mint,
            quote_mint,
            lp_mint: Pubkey::new_unique(),
            pool_base_token_account: Pubkey::new_unique(),
            pool_quote_token_account: Pubkey::new_unique(),
            creator: Pubkey::new_unique(),
            coin_creator: Pubkey::new_unique(),
            is_mayhem_mode: false,
            is_cashback_coin: false,
            virtual_quote_reserves: 0,
            creator_fee_bps: 0,
            is_holder_reward: false,
            protocol_fees: 0,
            creator_fees: 0,
            base_token_program: spl_token::ID,
            quote_token_program: spl_token::ID,
        }
    }

    fn test_client() -> PumpSwapClient<std::sync::Arc<RpcClient>> {
        PumpSwapClient::new(std::sync::Arc::new(RpcClient::new(
            "http://localhost:1".to_string(),
        )))
    }

    fn pump_amm_ix(ixs: &[Instruction]) -> &Instruction {
        ixs.iter()
            .find(|ix| ix.program_id == crate::PUMP_SWAP_PROGRAM_ID)
            .expect("pump-amm ix present")
    }

    /// The ephemeral WSOL account = first account of the spl-token
    /// `InitializeAccount` ix (data tag 1) in the built sequence.
    fn wsol_seeded_account(ixs: &[Instruction]) -> Pubkey {
        ixs.iter()
            .find(|ix| ix.program_id == spl_token::ID && ix.data.first() == Some(&1))
            .expect("initialize_account ix present")
            .accounts[0]
            .pubkey
    }

    #[test]
    fn token_buy_uses_sell_ix_with_wsol_as_base_on_sol_base_pool() {
        let client = test_client();
        let info = pool_info(true);
        let payer = Pubkey::new_unique();
        let ixs = client
            .build_token_buy_ixs(1_000_000, 1, true, &info, &payer, true)
            .unwrap();
        let ix = pump_amm_ix(&ixs);
        assert_eq!(ix.data[..8], [51, 230, 133, 164, 1, 127, 131, 173]);
        // account[5] = user_base_token_account must be the WSOL seeded account
        assert_eq!(ix.accounts[5].pubkey, wsol_seeded_account(&ixs));
        // account[6] = user_quote_token_account must be the token ATA
        let token_ata =
            spl_associated_token_account::get_associated_token_address(&payer, &info.token_mint());
        assert_eq!(ix.accounts[6].pubkey, token_ata);
    }

    #[test]
    fn token_buy_uses_buy_exact_quote_in_on_token_base_pool() {
        let client = test_client();
        let info = pool_info(false);
        let payer = Pubkey::new_unique();
        let ixs = client
            .build_token_buy_ixs(1_000_000, 1, true, &info, &payer, true)
            .unwrap();
        let ix = pump_amm_ix(&ixs);
        assert_eq!(ix.data[..8], BuyExactQuoteInInstruction::DISCRIMINATOR);
        let token_ata =
            spl_associated_token_account::get_associated_token_address(&payer, &info.token_mint());
        assert_eq!(ix.accounts[5].pubkey, token_ata);
        assert_eq!(ix.accounts[6].pubkey, wsol_seeded_account(&ixs));
    }

    #[test]
    fn token_sell_uses_buy_exact_quote_in_on_sol_base_pool() {
        let client = test_client();
        let info = pool_info(true);
        let payer = Pubkey::new_unique();
        let ixs = client
            .build_token_sell_ixs(500_000, 1, &info, &payer, false)
            .unwrap();
        let ix = pump_amm_ix(&ixs);
        assert_eq!(ix.data[..8], BuyExactQuoteInInstruction::DISCRIMINATOR);
        assert_eq!(ix.accounts[5].pubkey, wsol_seeded_account(&ixs));
        let token_ata =
            spl_associated_token_account::get_associated_token_address(&payer, &info.token_mint());
        assert_eq!(ix.accounts[6].pubkey, token_ata);
    }

    #[test]
    fn token_sell_uses_sell_ix_on_token_base_pool() {
        let client = test_client();
        let info = pool_info(false);
        let payer = Pubkey::new_unique();
        let ixs = client
            .build_token_sell_ixs(500_000, 1, &info, &payer, false)
            .unwrap();
        let ix = pump_amm_ix(&ixs);
        assert_eq!(ix.data[..8], [51, 230, 133, 164, 1, 127, 131, 173]);
        let token_ata =
            spl_associated_token_account::get_associated_token_address(&payer, &info.token_mint());
        assert_eq!(ix.accounts[5].pubkey, token_ata);
        assert_eq!(ix.accounts[6].pubkey, wsol_seeded_account(&ixs));
    }

    #[test]
    fn legacy_builders_orient_user_accounts_on_sol_base_pool() {
        let client = test_client();
        let info = pool_info(true);
        let payer = Pubkey::new_unique();
        let token_ata =
            spl_associated_token_account::get_associated_token_address(&payer, &info.token_mint());

        let buy = client
            .build_buy_ixs(1_000, 1_000_000, true, &info, &payer, true)
            .unwrap();
        let ix = pump_amm_ix(&buy);
        assert_eq!(ix.accounts[5].pubkey, wsol_seeded_account(&buy));
        assert_eq!(ix.accounts[6].pubkey, token_ata);

        let sell = client
            .build_sell_ixs(1_000_000, 1, &info, &payer, false)
            .unwrap();
        let ix = pump_amm_ix(&sell);
        assert_eq!(ix.accounts[5].pubkey, wsol_seeded_account(&sell));
        assert_eq!(ix.accounts[6].pubkey, token_ata);
    }

    #[test]
    fn wsol_funding_matches_spend_side() {
        let client = test_client();
        let payer = Pubkey::new_unique();
        let rent = Rent::default().minimum_balance(spl_token::state::Account::LEN);
        let sol_in = 250_000_000u64;

        let funding = |ixs: &[Instruction]| -> u64 {
            // create_account_with_seed lamports arg lives in the first system ix
            use solana_system_interface::instruction::SystemInstruction;
            for ix in ixs {
                if ix.program_id == solana_system_interface::program::ID
                    && let Ok((SystemInstruction::CreateAccountWithSeed { lamports, .. }, _)) =
                        bincode::serde::decode_from_slice::<SystemInstruction, _>(
                            &ix.data,
                            bincode::config::legacy(),
                        )
                {
                    return lamports;
                }
            }
            panic!("no create_account_with_seed found")
        };

        // token buy always wraps sol_in
        for sol_base in [true, false] {
            let info = pool_info(sol_base);
            let ixs = client
                .build_token_buy_ixs(sol_in, 1, true, &info, &payer, true)
                .unwrap();
            assert_eq!(funding(&ixs), rent + sol_in, "buy sol_base={sol_base}");
        }
        // token sell never wraps (receiver only)
        for sol_base in [true, false] {
            let info = pool_info(sol_base);
            let ixs = client
                .build_token_sell_ixs(1_000, 1, &info, &payer, false)
                .unwrap();
            assert_eq!(funding(&ixs), rent, "sell sol_base={sol_base}");
        }
    }
}

/// The `extend_account` gate: which pool accounts get an `extend_account`
/// instruction prepended, and which are already at the current layout.
///
/// [`POOL_ACCOUNT_NEW_SIZE`] is the current 301-byte live allocation and
/// [`PumpSwapClient::maybe_extend_pool_ix`] compares against it with `<`, so
/// the decision flips between a 300-byte account (extend) and a 301-byte one
/// (leave alone). While the constant read 300 a pool at exactly 300 bytes was
/// misclassified as current; these tests pin both sides of the boundary.
#[cfg(test)]
mod extend_account_gate_tests {
    use super::*;
    use crate::state::PoolInfo;

    /// Real mainnet pool accounts: a legacy short one and a current-layout one.
    const POOL_LEGACY_SHORT: &[u8] =
        include_bytes!("../tests/fixtures/pools/pool_legacy_short.bin");
    const POOL_CURRENT: &[u8] =
        include_bytes!("../tests/fixtures/pools/pool_sol_base_flat_fee.bin");

    /// Anchor discriminator of pump-amm's `extend_account`.
    const EXTEND_ACCOUNT_DISCRIMINATOR: [u8; 8] = [234, 102, 194, 203, 150, 72, 62, 229];

    fn pool_info_with_len(pool: Pubkey, len: usize) -> PoolInfo {
        PoolInfo {
            pool,
            pool_account_data_len: len,
            base_mint: WRAPPED_SOL_MINT,
            quote_mint: Pubkey::new_unique(),
            lp_mint: Pubkey::new_unique(),
            pool_base_token_account: Pubkey::new_unique(),
            pool_quote_token_account: Pubkey::new_unique(),
            creator: Pubkey::new_unique(),
            coin_creator: Pubkey::new_unique(),
            is_mayhem_mode: false,
            is_cashback_coin: false,
            virtual_quote_reserves: 0,
            creator_fee_bps: 0,
            is_holder_reward: false,
            protocol_fees: 0,
            creator_fees: 0,
            base_token_program: spl_token::ID,
            quote_token_program: spl_token::ID,
        }
    }

    fn gate(len: usize, payer: &Pubkey, pool: &Pubkey) -> Option<Instruction> {
        PumpSwapClient::<std::sync::Arc<RpcClient>>::maybe_extend_pool_ix(
            &pool_info_with_len(*pool, len),
            payer,
        )
        .expect("gate never fails for a well-formed pool")
    }

    /// One byte below the boundary extends; exactly at it does not. 300 is the
    /// case the old constant got wrong.
    #[test]
    fn gate_flips_between_300_and_301_bytes() {
        let payer = Pubkey::new_unique();
        let pool = Pubkey::new_unique();

        assert_eq!(POOL_ACCOUNT_NEW_SIZE, 301, "boundary moved");

        let below = gate(POOL_ACCOUNT_NEW_SIZE - 1, &payer, &pool)
            .expect("300-byte pool predates the current layout and must be extended");
        assert_eq!(below.program_id, PUMP_SWAP_PROGRAM_ID);
        assert_eq!(below.data, EXTEND_ACCOUNT_DISCRIMINATOR);
        assert_eq!(below.accounts[0].pubkey, pool, "extends the pool account");
        assert_eq!(below.accounts[1].pubkey, payer, "payer signs");

        assert!(
            gate(POOL_ACCOUNT_NEW_SIZE, &payer, &pool).is_none(),
            "301-byte pool is already at the current layout"
        );
    }

    /// The gate is monotonic across the boundary, not just correct at it.
    #[test]
    fn gate_extends_everything_shorter_and_nothing_longer() {
        let payer = Pubkey::new_unique();
        let pool = Pubkey::new_unique();

        for len in [0, 245, 271, 299, 300] {
            assert!(
                gate(len, &payer, &pool).is_some(),
                "{len} bytes must extend"
            );
        }
        for len in [301, 302, 400] {
            assert!(
                gate(len, &payer, &pool).is_none(),
                "{len} bytes must not extend"
            );
        }
    }

    /// The boundary against real bytes: the constant is only correct if a live
    /// current-layout account lands on the non-extending side of it.
    #[test]
    fn gate_matches_real_pool_fixtures() {
        let payer = Pubkey::new_unique();
        let decode = |data: &[u8]| {
            PoolInfo::from_account_data(Pubkey::new_unique(), data, spl_token::ID, spl_token::ID)
                .expect("fixture decodes")
        };

        let legacy = decode(POOL_LEGACY_SHORT);
        assert_eq!(legacy.pool_account_data_len, 271);
        assert!(
            PumpSwapClient::<std::sync::Arc<RpcClient>>::maybe_extend_pool_ix(&legacy, &payer)
                .unwrap()
                .is_some(),
            "legacy 271-byte pool must be extended"
        );

        let current = decode(POOL_CURRENT);
        assert_eq!(
            current.pool_account_data_len, POOL_ACCOUNT_NEW_SIZE,
            "live pool accounts are 301 bytes"
        );
        assert!(
            PumpSwapClient::<std::sync::Arc<RpcClient>>::maybe_extend_pool_ix(&current, &payer)
                .unwrap()
                .is_none(),
            "current-layout pool must not be extended"
        );
    }
}
