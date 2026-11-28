use solana_sdk::pubkey;
use solana_sdk::pubkey::Pubkey;

/// pump-amm AMM program (PumpSwap).
pub const PUMP_SWAP_PROGRAM_ID: Pubkey = pubkey!("pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA");

/// pump.fun bonding-curve program — used for creator-fee distribution.
pub const PUMPFUN_PROGRAM: Pubkey = pubkey!("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P");

/// pump.fun `Global` account, PDA `["global"]` under [`PUMPFUN_PROGRAM`].
pub const PUMPFUN_GLOBAL: Pubkey = pubkey!("4wTV1YmiEkRvAtNtsSGPtUrqRYQMe5SKy2uB4Jjaxnjf");

/// pump.fun event-authority PDA — used by the bonding-curve program's
/// `distribute_creator_fees` instruction.
pub const PUMPFUN_EVENT_AUTHORITY: Pubkey = pubkey!("Ce6TQqeHC9p8KetsN6JsjHK7UTZk7nasjjnr7XxXp9F1");

/// One coin's pump.fun creator vault, kept only so the constant does not
/// disappear from the public API.
///
/// The creator vault is **per creator**, not global: pump.fun derives it as
/// `["creator-vault", creator]`, which
/// [`pump_creator_vault_pda`](crate::util::pump_creator_vault_pda) computes.
/// This address is one such PDA and is wrong for every other coin.
#[deprecated(
    since = "0.6.0",
    note = "the creator vault is per creator; use util::pump_creator_vault_pda(creator)"
)]
pub const PUMP_CREATOR_VAULT: Pubkey = pubkey!("8CoWk2ZYjsBZEy8yLqWEK9mtZ8tkAbAFrbmtyyuhEqGg");

/// Metaplex Token Metadata program.
///
/// `set_coin_creator` reads the base mint's metadata account, derived with
/// [`token_metadata_pda`](crate::util::token_metadata_pda), to resolve the
/// creator it writes onto the pool.
pub const TOKEN_METADATA_PROGRAM: Pubkey = pubkey!("metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s");

/// pump fee program — owns fee_config and exposes `get_fees`.
pub const FEE_PROGRAM: Pubkey = pubkey!("pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ");

/// pump-amm event-authority PDA (`["__event_authority"]` under pump-amm).
pub const EVENT_AUTHORITY: Pubkey = pubkey!("GS4CU59F31iL7aR2Q8zVS8DRrcRnXX1yjQ66TqNVQnaR");

/// pump-amm GlobalConfig account.
pub const GLOBAL_CONFIG: Pubkey = pubkey!("ADyA8hdefvWN2dbGGWFotbzWxrAvLW83WG6QCVXvJKqw");

/// Size in bytes of a current pool account, Anchor discriminator included.
///
/// Live mainnet pools allocate 301 bytes: an 8-byte discriminator, the
/// 237-byte [`Pool`](crate::Pool) struct, the 16-byte
/// `virtual_quote_reserves` that follows it, and trailing fields and reserved
/// space.
/// Pools allocated before the layout was extended are shorter — the
/// `pool_legacy_short.bin` fixture is a real 271-byte one — and the
/// high-level build helpers prepend `extend_account` for them.
///
/// This is a threshold, not a decode bound:
/// [`PoolInfo::from_account_data`](crate::PoolInfo::from_account_data) reads
/// fields at fixed offsets and accepts accounts on either side of it.
pub const POOL_ACCOUNT_NEW_SIZE: usize = 301;

/// Global volume accumulator account (PDA `["global_volume_accumulator"]` under
/// pump-amm; address is stable, pinned as a constant for convenience).
pub const GLOBAL_VOLUME_ACCUMULATOR: Pubkey =
    pubkey!("C2aFPdENg4A2HQsmrd5rTw5TaYBX5Ku887cWjbFKtZpw");

/// Wrapped-SOL native mint.
pub const WRAPPED_SOL_MINT: Pubkey = pubkey!("So11111111111111111111111111111111111111112");

/// pump-amm `GlobalConfig.protocol_fee_recipients` as read from mainnet at
/// slot 474750410 (2026-11-28). The swap program accepts any of the eight on
/// a pool that is not in Mayhem mode.
///
/// **A fallback, not the source of truth.** The program admin can replace the
/// list at any time: between 2026-11-24 and 2026-11-26 all eight keys were
/// replaced, and every swap built from the previous values failed with
/// `Custom(6013)`, `InvalidProtocolFeeRecipient`. The swap builders use this
/// constant only until live lists are installed; see
/// [`fee_recipients`](mod@crate::fee_recipients) and
/// [`PumpSwapClient::refresh_fee_recipients`](crate::PumpSwapClient::refresh_fee_recipients).
pub const PROTOCOL_FEE_RECIPIENTS: [Pubkey; 8] = [
    pubkey!("2aSWZ3QXsNLVVBr1UB1HxSw7sqMRR2pv2qa5ohsTi5Gp"),
    pubkey!("3Mqk6qHEj7r3TFNFYjCP85a5venbp2mefYQTSKVVchBC"),
    pubkey!("A3cm36KqisUXVTSRCK6VQ7kvXLene4gsbQedhcd5MujQ"),
    pubkey!("BWNNnhN6id5j71h5wfkzmXjnV2fgF9zA61FqGJJjnakw"),
    pubkey!("DrcDxWxLi3i7Yd7cTyCyd44DE7pwS9BvFxSsPx1c7XTv"),
    pubkey!("EAN7utdjyxhKVaqA69DRyxW5ffBhnidRZfifmfhwUgPm"),
    pubkey!("Eh7hTLi6iMbT55jAEYVgtN5QaSb6z9Ytzwxs2LGG5qg4"),
    pubkey!("Fso3Ggq2Um1pQT6Uzq8wDicgRh62vANYZUT8uqJd2fXh"),
];

/// pump-amm GlobalConfig reserved fee recipients used for Mayhem-mode pools.
///
/// The live config stores one `reserved_fee_recipient` plus seven
/// `reserved_fee_recipients`; the program accepts any of these when the pool
/// is in Mayhem mode.
///
/// Unchanged on mainnet as of slot 474750410 (2026-11-28), but a fallback
/// that can go stale in the same way as [`PROTOCOL_FEE_RECIPIENTS`].
pub const RESERVED_FEE_RECIPIENTS: [Pubkey; 8] = [
    pubkey!("GesfTA3X2arioaHp8bbKdjG9vJtskViWACZoYvxp4twS"),
    pubkey!("4budycTjhs9fD6xw62VBducVTNgMgJJ5BgtKq7mAZwn6"),
    pubkey!("8SBKzEQU4nLSzcwF4a74F2iaUDQyTfjGndn6qUWBnrpR"),
    pubkey!("4UQeTP1T39KZ9Sfxzo3WR5skgsaP6NZa87BAkuazLEKH"),
    pubkey!("8sNeir4QsLsJdYpc9RZacohhK1Y5FLU3nC5LXgYB4aa6"),
    pubkey!("Fh9HmeLNUMVCvejxCtCL2DbYaRyBFVJ5xrWkLnMH6fdk"),
    pubkey!("463MEnMeGyJekNZFQSTUABBEbLnvMTALbT6ZmsxAbAdq"),
    pubkey!("6AUH3WEHucYZyC61hqpqYUWVto5qA5hjHuNQ32GNnNxA"),
];

/// pump-amm GlobalConfig.buyback_fee_recipients (size 8). PDAs owned by the
/// fee_program. The SDK appends one of these (and its quote ATA) as
/// `remaining_accounts` on every Buy/Sell.
///
/// Unchanged on mainnet as of slot 474750410 (2026-11-28), but a fallback
/// that can go stale in the same way as [`PROTOCOL_FEE_RECIPIENTS`].
pub const BUYBACK_FEE_RECIPIENTS: [Pubkey; 8] = [
    pubkey!("5YxQFdt3Tr9zJLvkFccqXVUwhdTWJQc1fFg2YPbxvxeD"),
    pubkey!("9M4giFFMxmFGXtc3feFzRai56WbBqehoSeRE5GK7gf7"),
    pubkey!("GXPFM2caqTtQYC2cJ5yJRi9VDkpsYZXzYdwYpGnLmtDL"),
    pubkey!("3BpXnfJaUTiwXnJNe7Ej1rcbzqTTQUvLShZaWazebsVR"),
    pubkey!("5cjcW9wExnJJiqgLjq7DEG75Pm6JBgE1hNv4B2vHXUW6"),
    pubkey!("EHAAiTxcdDwQ3U4bU6YcMsQGaekdzLS3B5SmYo46kJtL"),
    pubkey!("5eHhjP8JaYkz83CWwvGU2uMUXefd3AazWGx4gpcuEEYD"),
    pubkey!("A7hAgCzFw14fejgCp387JUJRMNyz4j89JKnhtKU8piqW"),
];
