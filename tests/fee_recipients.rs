//! Swaps must name fee recipients from the live `GlobalConfig`, not from the
//! lists compiled into the crate.
//!
//! Two byte-for-byte mainnet snapshots of `GlobalConfig` drive the offline
//! tests: `global_config_2026-09-19.bin` (slot 448452407) holds the protocol
//! fee recipients the admin replaced between 2026-11-24 and 2026-11-26, and
//! `global_config.bin` (slot 474750410, 2026-11-28) holds their replacements.
//!
//! The installed lists are process-wide, so every test that installs or
//! clears them holds [`installed_lists`] for its whole body.
//!
//! ```text
//! cargo test --test fee_recipients -- --ignored
//! RPC_URL=https://my-private-rpc cargo test --test fee_recipients -- --ignored
//! ```

use pump_swap_sdk::{
    BUYBACK_FEE_RECIPIENTS, FeeRecipients, GlobalConfig, PROTOCOL_FEE_RECIPIENTS, PoolInfo,
    PumpSwapClient, RESERVED_FEE_RECIPIENTS, WRAPPED_SOL_MINT, clear_fee_recipients,
    fee_recipients, fee_recipients_age, make_buy_exact_quote_in_instruction, make_buy_instruction,
    make_sell_instruction, set_fee_recipients, update_fee_recipients,
};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::instruction::Instruction;
use solana_sdk::pubkey::Pubkey;
use spl_associated_token_account::get_associated_token_address_with_program_id;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const CURRENT_GLOBAL_CONFIG: &[u8] = include_bytes!("fixtures/global_config.bin");
const REPLACED_GLOBAL_CONFIG: &[u8] = include_bytes!("fixtures/global_config_2026-09-19.bin");

/// Index of `protocol_fee_recipient` in a buy or sell; its token account
/// follows it.
const PROTOCOL_FEE_RECIPIENT_INDEX: usize = 9;

/// Enough builds that a pick from the wrong list of eight would show up.
const BUILDS: usize = 64;

fn current_config() -> GlobalConfig {
    GlobalConfig::from_account_data(CURRENT_GLOBAL_CONFIG).expect("fixture decodes")
}

fn replaced_config() -> GlobalConfig {
    GlobalConfig::from_account_data(REPLACED_GLOBAL_CONFIG).expect("fixture decodes")
}

/// Serializes the tests that touch the process-wide lists, and leaves the
/// compiled-in fallback in place before and after each of them.
struct InstalledLists(#[allow(dead_code)] MutexGuard<'static, ()>);

impl Drop for InstalledLists {
    fn drop(&mut self) {
        clear_fee_recipients();
    }
}

fn installed_lists() -> InstalledLists {
    static LOCK: Mutex<()> = Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    clear_fee_recipients();
    InstalledLists(guard)
}

fn key(byte: u8) -> Pubkey {
    Pubkey::new_from_array([byte; 32])
}

fn pool(is_mayhem_mode: bool) -> PoolInfo {
    PoolInfo {
        pool: Pubkey::new_unique(),
        pool_account_data_len: 301,
        base_mint: Pubkey::new_unique(),
        quote_mint: WRAPPED_SOL_MINT,
        lp_mint: Pubkey::new_unique(),
        pool_base_token_account: Pubkey::new_unique(),
        pool_quote_token_account: Pubkey::new_unique(),
        creator: Pubkey::new_unique(),
        coin_creator: Pubkey::new_unique(),
        is_mayhem_mode,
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

/// One of each swap instruction the SDK builds, through the free builders and
/// through the client's `build_*_ixs` paths.
fn every_swap(pool: &PoolInfo) -> Vec<Instruction> {
    let user = Pubkey::new_unique();
    let base = Pubkey::new_unique();
    let quote = Pubkey::new_unique();
    let mut swaps = vec![
        make_buy_instruction(1, 2, true, pool, &user, &base, &quote).expect("buy"),
        make_buy_exact_quote_in_instruction(2, 1, true, pool, &user, &base, &quote)
            .expect("buy_exact_quote_in"),
        make_sell_instruction(1, 0, pool, &user, &base, &quote).expect("sell"),
    ];

    // Never dialed: the `build_*_ixs` methods make no RPC call.
    let client = PumpSwapClient::new(Arc::new(RpcClient::new("http://127.0.0.1:1".to_string())));
    let built = [
        client.build_buy_ixs(1, 2, true, pool, &user, true),
        client.build_buy_exact_quote_in_ixs(2, 1, true, pool, &user, true),
        client.build_sell_ixs(1, 0, pool, &user, true),
        client.build_token_buy_ixs(2, 1, true, pool, &user, true),
        client.build_token_sell_ixs(1, 0, pool, &user, true),
    ];
    for ixs in built {
        let ixs = ixs.expect("build_*_ixs");
        let before = swaps.len();
        swaps.extend(
            ixs.into_iter()
                .filter(|ix| ix.program_id == pump_swap_sdk::PUMP_SWAP_PROGRAM_ID),
        );
        assert_eq!(swaps.len(), before + 1, "one swap per build_*_ixs call");
    }
    swaps
}

/// The `(protocol, buyback)` fee recipients a swap names, after checking that
/// each is followed by its own quote token account.
fn recipients_of(swap: &Instruction, pool: &PoolInfo) -> (Pubkey, Pubkey) {
    let quote_ata = |owner: &Pubkey| {
        get_associated_token_address_with_program_id(
            owner,
            &pool.quote_mint,
            &pool.quote_token_program,
        )
    };
    let accounts = &swap.accounts;

    let protocol = accounts[PROTOCOL_FEE_RECIPIENT_INDEX].pubkey;
    assert_eq!(
        accounts[PROTOCOL_FEE_RECIPIENT_INDEX + 1].pubkey,
        quote_ata(&protocol),
        "protocol fee recipient token account"
    );

    // The buyback recipient and its token account are always the last two.
    let buyback = accounts[accounts.len() - 2].pubkey;
    assert_eq!(
        accounts[accounts.len() - 1].pubkey,
        quote_ata(&buyback),
        "buyback fee recipient token account"
    );
    (protocol, buyback)
}

/// Build every swap [`BUILDS`] times and require each one to draw its
/// recipients from `protocol` and `buyback`.
fn assert_swaps_draw_from(pool: &PoolInfo, protocol: &[Pubkey], buyback: &[Pubkey]) {
    for _ in 0..BUILDS {
        for swap in every_swap(pool) {
            let (protocol_pick, buyback_pick) = recipients_of(&swap, pool);
            assert!(
                protocol.contains(&protocol_pick),
                "protocol fee recipient {protocol_pick} is not in {protocol:?}"
            );
            assert!(
                buyback.contains(&buyback_pick),
                "buyback fee recipient {buyback_pick} is not in {buyback:?}"
            );
        }
    }
}

#[test]
fn the_current_snapshot_decodes_to_three_full_lists() {
    let lists = FeeRecipients::from_global_config(&current_config()).expect("usable lists");
    assert_eq!(lists.protocol().len(), 8);
    assert_eq!(lists.reserved().len(), 8);
    assert_eq!(lists.buyback().len(), 8);
    assert_eq!(
        lists.protocol()[0].to_string(),
        "2aSWZ3QXsNLVVBr1UB1HxSw7sqMRR2pv2qa5ohsTi5Gp"
    );
    assert_eq!(
        lists.protocol()[7].to_string(),
        "Fso3Ggq2Um1pQT6Uzq8wDicgRh62vANYZUT8uqJd2fXh"
    );
}

/// The compiled-in fallback is the 2026-11-28 snapshot, list for list.
#[test]
fn the_compiled_in_fallback_matches_the_current_snapshot() {
    let lists = FeeRecipients::from_global_config(&current_config()).expect("usable lists");
    assert_eq!(lists, FeeRecipients::compiled_in());
    assert_eq!(lists.protocol(), PROTOCOL_FEE_RECIPIENTS);
    assert_eq!(lists.reserved(), RESERVED_FEE_RECIPIENTS);
    assert_eq!(lists.buyback(), BUYBACK_FEE_RECIPIENTS);
}

/// What broke 0.8.0: every protocol fee recipient was replaced, so no key the
/// crate had compiled in was still accepted. The other two lists did not move.
#[test]
fn the_admin_replaced_all_eight_protocol_fee_recipients() {
    let replaced = FeeRecipients::from_global_config(&replaced_config()).expect("usable lists");
    let current = FeeRecipients::from_global_config(&current_config()).expect("usable lists");

    for key in replaced.protocol() {
        assert!(!current.protocol().contains(key), "{key} survived");
    }
    assert_eq!(replaced.reserved(), current.reserved());
    assert_eq!(replaced.buyback(), current.buyback());
}

#[test]
fn swaps_use_the_compiled_in_lists_until_lists_are_installed() {
    let _lists = installed_lists();

    assert_eq!(fee_recipients(), FeeRecipients::compiled_in());
    assert_eq!(fee_recipients_age(), None);
    assert_swaps_draw_from(
        &pool(false),
        &PROTOCOL_FEE_RECIPIENTS,
        &BUYBACK_FEE_RECIPIENTS,
    );
    assert_swaps_draw_from(
        &pool(true),
        &RESERVED_FEE_RECIPIENTS,
        &BUYBACK_FEE_RECIPIENTS,
    );
}

#[test]
fn installed_lists_replace_the_fallback_in_every_swap_builder() {
    let _lists = installed_lists();
    let protocol = [key(1), key(2)];
    let reserved = [key(3)];
    let buyback = [key(4), key(5), key(6)];
    let lists = FeeRecipients::new(&protocol, &reserved, &buyback).expect("usable lists");

    assert!(set_fee_recipients(lists.clone()), "differs from fallback");
    assert_eq!(fee_recipients(), lists);
    assert!(fee_recipients_age().is_some());
    assert_swaps_draw_from(&pool(false), &protocol, &buyback);

    assert!(!set_fee_recipients(lists), "same lists again");
}

#[test]
fn a_mayhem_pool_draws_from_the_installed_reserved_list() {
    let _lists = installed_lists();
    let protocol = [key(1), key(2)];
    let reserved = [key(3), key(4)];
    let buyback = [key(5)];
    set_fee_recipients(FeeRecipients::new(&protocol, &reserved, &buyback).expect("usable lists"));

    assert_swaps_draw_from(&pool(true), &reserved, &buyback);
    assert_swaps_draw_from(&pool(false), &protocol, &buyback);
}

/// The rotation itself: a process that loaded the lists before the admin
/// replaced them builds valid swaps again after one update.
#[test]
fn updating_from_global_config_follows_a_replaced_list() {
    let _lists = installed_lists();
    let replaced = replaced_config();
    let current = current_config();

    update_fee_recipients(&replaced).expect("usable lists");
    assert_swaps_draw_from(
        &pool(false),
        &replaced.protocol_fee_recipients,
        &replaced.buyback_fee_recipients,
    );

    assert!(update_fee_recipients(&current).expect("usable lists"));
    assert_swaps_draw_from(
        &pool(false),
        &current.protocol_fee_recipients,
        &current.buyback_fee_recipients,
    );
    assert_swaps_draw_from(
        &pool(true),
        &current.all_reserved_fee_recipients(),
        &current.buyback_fee_recipients,
    );

    assert!(
        !update_fee_recipients(&current).expect("usable lists"),
        "unchanged"
    );
}

#[test]
fn an_unset_slot_is_never_picked() {
    let _lists = installed_lists();
    let mut config = current_config();
    let kept_protocol = [
        config.protocol_fee_recipients[2],
        config.protocol_fee_recipients[5],
    ];
    for (index, slot) in config.protocol_fee_recipients.iter_mut().enumerate() {
        if index != 2 && index != 5 {
            *slot = Pubkey::default();
        }
    }
    config.reserved_fee_recipient = Pubkey::default();
    config.buyback_fee_recipients[0] = Pubkey::default();

    update_fee_recipients(&config).expect("usable lists");
    let lists = fee_recipients();
    assert_eq!(lists.protocol(), kept_protocol);
    assert_eq!(lists.reserved(), config.reserved_fee_recipients);
    assert_eq!(lists.buyback(), &config.buyback_fee_recipients[1..]);

    assert_swaps_draw_from(
        &pool(false),
        &kept_protocol,
        &config.buyback_fee_recipients[1..],
    );
    assert_swaps_draw_from(
        &pool(true),
        &config.reserved_fee_recipients,
        &config.buyback_fee_recipients[1..],
    );
}

/// One emptied list keeps its current value and does not hold back the others.
#[test]
fn an_emptied_list_keeps_its_current_value() {
    let _lists = installed_lists();
    let replaced = replaced_config();
    update_fee_recipients(&replaced).expect("usable lists");

    let mut config = current_config();
    config.reserved_fee_recipient = Pubkey::default();
    config.reserved_fee_recipients = [Pubkey::default(); 7];
    config.buyback_fee_recipients = [key(9); 8];

    assert!(
        FeeRecipients::from_global_config(&config).is_err(),
        "the strict constructor refuses the emptied list"
    );
    assert!(update_fee_recipients(&config).expect("two usable lists"));

    let lists = fee_recipients();
    assert_eq!(lists.protocol(), config.protocol_fee_recipients);
    assert_eq!(lists.reserved(), replaced.all_reserved_fee_recipients());
    assert_eq!(lists.buyback(), config.buyback_fee_recipients);
}

/// A `GlobalConfig` with nothing usable installs nothing, whether lists were
/// installed before it or not.
#[test]
fn a_global_config_with_no_recipients_is_refused() {
    let _lists = installed_lists();
    let mut empty = current_config();
    empty.protocol_fee_recipients = [Pubkey::default(); 8];
    empty.reserved_fee_recipient = Pubkey::default();
    empty.reserved_fee_recipients = [Pubkey::default(); 7];
    empty.buyback_fee_recipients = [Pubkey::default(); 8];

    assert!(update_fee_recipients(&empty).is_err());
    assert_eq!(fee_recipients(), FeeRecipients::compiled_in());
    assert_eq!(fee_recipients_age(), None, "nothing was installed");

    let installed = FeeRecipients::new(&[key(1)], &[key(2)], &[key(3)]).expect("usable lists");
    set_fee_recipients(installed.clone());
    assert!(update_fee_recipients(&empty).is_err());
    assert_eq!(fee_recipients(), installed);
    assert_swaps_draw_from(&pool(false), &[key(1)], &[key(3)]);
}

#[test]
fn clearing_puts_the_builders_back_on_the_fallback() {
    let _lists = installed_lists();
    set_fee_recipients(FeeRecipients::new(&[key(1)], &[key(2)], &[key(3)]).expect("usable lists"));

    clear_fee_recipients();

    assert_eq!(fee_recipients(), FeeRecipients::compiled_in());
    assert_eq!(fee_recipients_age(), None);
}

mod live {
    use super::*;
    use solana_client::rpc_config::RpcSimulateTransactionConfig;
    use solana_commitment_config::CommitmentConfig;
    use solana_native_token::LAMPORTS_PER_SOL;
    use solana_sdk::message::Message;
    use solana_sdk::transaction::Transaction;
    use std::str::FromStr;

    /// A funded mainnet account, used only as the simulated fee payer:
    /// simulation needs no signature.
    const SIM_PAYER: &str = "EuNMMpT6Yeh2aydm4PoQ9dWtq8Lk53S6tNnVFq41gFDt";

    /// A token-base, SOL-quoted pool that is not in Mayhem mode.
    const POOL: &str = "2Y8QhdP4Zox3mTKiJNpCQiFqUncHDE69LKZnTyvFjeqG";

    /// The program's `InvalidProtocolFeeRecipient`, as `simulate_transaction`
    /// reports it.
    const INVALID_PROTOCOL_FEE_RECIPIENT: &str = "Custom(6013)";

    fn client() -> PumpSwapClient<Arc<RpcClient>> {
        let url = std::env::var("RPC_URL")
            .unwrap_or_else(|_| "https://api.mainnet-beta.solana.com".to_string());
        PumpSwapClient::new(Arc::new(RpcClient::new_with_commitment(
            url,
            CommitmentConfig::confirmed(),
        )))
    }

    /// Simulate a 0.001 SOL buy built from whatever lists are installed.
    async fn simulate_buy(client: &PumpSwapClient<Arc<RpcClient>>) -> Option<String> {
        let payer = Pubkey::from_str(SIM_PAYER).expect("valid pubkey");
        let pool_info = client
            .load_pool(&Pubkey::from_str(POOL).expect("valid pubkey"))
            .await
            .expect("load pool");
        assert!(!pool_info.is_mayhem_mode, "{POOL} entered Mayhem mode");

        // Slippage is not under test: accept any amount out.
        let ixs = client
            .build_token_buy_ixs(LAMPORTS_PER_SOL / 1_000, 1, true, &pool_info, &payer, true)
            .expect("build instructions");
        let mut tx = Transaction::new_unsigned(Message::new(&ixs, Some(&payer)));
        tx.message.recent_blockhash = solana_sdk::hash::Hash::default();

        let result = client
            .rpc
            .simulate_transaction_with_config(
                &tx,
                RpcSimulateTransactionConfig {
                    sig_verify: false,
                    replace_recent_blockhash: true,
                    commitment: Some(CommitmentConfig::confirmed()),
                    ..RpcSimulateTransactionConfig::default()
                },
            )
            .await
            .expect("simulate");
        result.value.err.map(|err| format!("{err:?}"))
    }

    #[tokio::test]
    #[ignore = "hits mainnet RPC"]
    async fn live_refresh_installs_the_lists_of_the_live_global_config() {
        let _lists = installed_lists();
        let client = client();

        client.refresh_fee_recipients().await.expect("refresh");

        let config = client.fetch_global_config().await.expect("fetch config");
        assert_eq!(
            fee_recipients(),
            FeeRecipients::from_global_config(&config).expect("usable lists")
        );
        assert!(fee_recipients_age().is_some());
    }

    /// The 0.8.0 failure and its fix, end to end: the program rejects a buy
    /// naming a replaced recipient and accepts the same buy after a refresh.
    #[tokio::test]
    #[ignore = "hits mainnet RPC"]
    async fn live_buy_fails_with_replaced_recipients_and_simulates_after_a_refresh() {
        let _lists = installed_lists();
        let client = client();

        update_fee_recipients(&replaced_config()).expect("usable lists");
        let stale = simulate_buy(&client).await;
        assert!(
            stale
                .as_deref()
                .is_some_and(|err| err.contains(INVALID_PROTOCOL_FEE_RECIPIENT)),
            "expected {INVALID_PROTOCOL_FEE_RECIPIENT} from the replaced list, got {stale:?}"
        );

        assert!(client.refresh_fee_recipients().await.expect("refresh"));
        let fresh = simulate_buy(&client).await;
        assert!(fresh.is_none(), "buy failed after a refresh: {fresh:?}");
    }
}
