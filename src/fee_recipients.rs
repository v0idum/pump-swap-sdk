//! The fee recipients a swap has to name, read from pump-amm's
//! [`GlobalConfig`].
//!
//! Every buy and sell passes one protocol fee recipient and one buyback fee
//! recipient, and the program rejects a swap whose recipient is not in the
//! matching `GlobalConfig` list. The program admin can replace those lists at
//! any time: between 2026-11-24 and 2026-11-26 all eight protocol fee
//! recipients were replaced, and every swap built from the old list failed
//! with `Custom(6013)`, `InvalidProtocolFeeRecipient`.
//!
//! So the lists are data, not constants. This module keeps one process-wide
//! set of them, which every swap builder in the crate draws from:
//!
//! - Until lists are installed, the builders use the compiled-in
//!   [`PROTOCOL_FEE_RECIPIENTS`], [`RESERVED_FEE_RECIPIENTS`] and
//!   [`BUYBACK_FEE_RECIPIENTS`]. Those are a snapshot and go stale the next
//!   time the admin changes the lists.
//! - [`PumpSwapClient::refresh_fee_recipients`](crate::PumpSwapClient::refresh_fee_recipients)
//!   reads `GlobalConfig` and installs its lists. Call it at startup, again
//!   every few minutes, and at once after a swap fails with `Custom(6013)` or,
//!   for a replaced buyback recipient, `Custom(6053)`,
//!   `BuybackFeeRecipientNotAuthorized`.
//! - [`update_fee_recipients`] and [`set_fee_recipients`] install lists you
//!   already hold, without an RPC call.
//!
//! The lists are process-wide because the free instruction builders
//! ([`make_buy_instruction`](crate::make_buy_instruction) and the rest) take no
//! client. One process therefore builds swaps for one cluster's lists.

use crate::constants::{BUYBACK_FEE_RECIPIENTS, PROTOCOL_FEE_RECIPIENTS, RESERVED_FEE_RECIPIENTS};
use crate::state::GlobalConfig;
use anyhow::{Result, bail};
use log::warn;
use rand::seq::IndexedRandom;
use solana_sdk::pubkey::Pubkey;
use std::sync::{LazyLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

/// How old the installed lists may be before the client's own swap methods
/// (`buy`, `sell`, `buy_exact_quote_in` and the `simulate_*` methods) read
/// `GlobalConfig` again before building.
pub const FEE_RECIPIENTS_MAX_AGE: Duration = Duration::from_secs(600);

/// The three fee recipient lists of a [`GlobalConfig`], ready to pick from.
///
/// Each list holds at least one key and no all-zero key, so a pick always has
/// something to return. An all-zero slot is an unset slot on chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeeRecipients {
    protocol: Vec<Pubkey>,
    reserved: Vec<Pubkey>,
    buyback: Vec<Pubkey>,
}

impl FeeRecipients {
    /// Build the lists from keys you already hold. All-zero keys are dropped.
    ///
    /// Fails if any list has no key left, naming the list.
    pub fn new(protocol: &[Pubkey], reserved: &[Pubkey], buyback: &[Pubkey]) -> Result<Self> {
        let lists = Self {
            protocol: usable(protocol),
            reserved: usable(reserved),
            buyback: usable(buyback),
        };
        for (name, list) in lists.named() {
            if list.is_empty() {
                bail!("{name} fee recipient list has no usable key");
            }
        }
        Ok(lists)
    }

    /// The lists of a decoded [`GlobalConfig`]. All-zero slots are dropped.
    ///
    /// Fails if any of the three lists has no key left. To keep the installed
    /// value of such a list and take the others, use [`update_fee_recipients`].
    pub fn from_global_config(config: &GlobalConfig) -> Result<Self> {
        Self::new(
            &config.protocol_fee_recipients,
            &config.all_reserved_fee_recipients(),
            &config.buyback_fee_recipients,
        )
    }

    /// The lists compiled into this crate version: [`PROTOCOL_FEE_RECIPIENTS`],
    /// [`RESERVED_FEE_RECIPIENTS`] and [`BUYBACK_FEE_RECIPIENTS`].
    ///
    /// A snapshot of mainnet, used only until live lists are installed.
    pub fn compiled_in() -> Self {
        Self {
            protocol: PROTOCOL_FEE_RECIPIENTS.to_vec(),
            reserved: RESERVED_FEE_RECIPIENTS.to_vec(),
            buyback: BUYBACK_FEE_RECIPIENTS.to_vec(),
        }
    }

    /// `GlobalConfig.protocol_fee_recipients`: accepted on pools that are not
    /// in Mayhem mode.
    pub fn protocol(&self) -> &[Pubkey] {
        &self.protocol
    }

    /// `GlobalConfig.reserved_fee_recipient` followed by
    /// `reserved_fee_recipients`: accepted on Mayhem-mode pools.
    pub fn reserved(&self) -> &[Pubkey] {
        &self.reserved
    }

    /// `GlobalConfig.buyback_fee_recipients`: one is passed on every swap.
    pub fn buyback(&self) -> &[Pubkey] {
        &self.buyback
    }

    /// The list a pool's protocol fee recipient must come from:
    /// [`Self::reserved`] for a Mayhem-mode pool, [`Self::protocol`] otherwise.
    pub fn for_pool(&self, is_mayhem_mode: bool) -> &[Pubkey] {
        if is_mayhem_mode {
            &self.reserved
        } else {
            &self.protocol
        }
    }

    fn named(&self) -> [(&'static str, &[Pubkey]); 3] {
        [
            ("protocol", &self.protocol),
            ("reserved", &self.reserved),
            ("buyback", &self.buyback),
        ]
    }

    /// These lists with each one replaced by `config`'s, except a list that
    /// `config` leaves without a usable key, which is kept. Returns the names
    /// of the kept lists alongside.
    fn updated_from(&self, config: &GlobalConfig) -> (Self, Vec<&'static str>) {
        let mut kept = Vec::new();
        let mut take = |name: &'static str, new: &[Pubkey], current: &[Pubkey]| {
            let new = usable(new);
            if new.is_empty() {
                kept.push(name);
                current.to_vec()
            } else {
                new
            }
        };
        let lists = Self {
            protocol: take("protocol", &config.protocol_fee_recipients, &self.protocol),
            reserved: take(
                "reserved",
                &config.all_reserved_fee_recipients(),
                &self.reserved,
            ),
            buyback: take("buyback", &config.buyback_fee_recipients, &self.buyback),
        };
        (lists, kept)
    }
}

fn usable(keys: &[Pubkey]) -> Vec<Pubkey> {
    keys.iter()
        .copied()
        .filter(|key| *key != Pubkey::default())
        .collect()
}

struct Installed {
    lists: FeeRecipients,
    at: Instant,
}

static INSTALLED: RwLock<Option<Installed>> = RwLock::new(None);
static COMPILED_IN: LazyLock<FeeRecipients> = LazyLock::new(FeeRecipients::compiled_in);

fn current(installed: &Option<Installed>) -> &FeeRecipients {
    installed
        .as_ref()
        .map_or(&*COMPILED_IN, |installed| &installed.lists)
}

/// The lists swap builders draw from right now: the installed ones, or
/// [`FeeRecipients::compiled_in`] if none have been installed.
pub fn fee_recipients() -> FeeRecipients {
    current(&INSTALLED.read().unwrap_or_else(PoisonError::into_inner)).clone()
}

/// Time since lists were last installed, or `None` if the builders are still
/// on the compiled-in fallback.
///
/// Installing lists equal to the current ones still resets this: it measures
/// when the lists were last confirmed, not when they last changed.
pub fn fee_recipients_age() -> Option<Duration> {
    INSTALLED
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(|installed| installed.at.elapsed())
}

/// Install `lists` for every swap built in this process from now on.
///
/// Returns whether they differ from the lists in use until now.
pub fn set_fee_recipients(lists: FeeRecipients) -> bool {
    let mut installed = INSTALLED.write().unwrap_or_else(PoisonError::into_inner);
    let changed = *current(&installed) != lists;
    *installed = Some(Installed {
        lists,
        at: Instant::now(),
    });
    changed
}

/// Install the lists of a decoded [`GlobalConfig`] for every swap built in
/// this process from now on. Returns whether any list changed.
///
/// This is [`PumpSwapClient::refresh_fee_recipients`](crate::PumpSwapClient::refresh_fee_recipients)
/// without the RPC call, for callers that already receive `GlobalConfig`, for
/// example from an account subscription.
///
/// All-zero slots are skipped. A list that `config` leaves without a usable
/// key keeps its current value and is reported with a `warn!`, so one emptied
/// list cannot hold back an update of the others. If `config` has no usable
/// key in any list, nothing is installed and this fails.
pub fn update_fee_recipients(config: &GlobalConfig) -> Result<bool> {
    let mut installed = INSTALLED.write().unwrap_or_else(PoisonError::into_inner);
    let (lists, kept) = current(&installed).updated_from(config);
    if kept.len() == 3 {
        bail!("GlobalConfig has no usable fee recipient in any list; keeping the current lists");
    }
    for name in kept {
        warn!("GlobalConfig has no usable {name} fee recipient; keeping the current {name} list");
    }
    let changed = *current(&installed) != lists;
    *installed = Some(Installed {
        lists,
        at: Instant::now(),
    });
    Ok(changed)
}

/// Drop the installed lists, putting the builders back on
/// [`FeeRecipients::compiled_in`]. Meant for tests.
pub fn clear_fee_recipients() {
    *INSTALLED.write().unwrap_or_else(PoisonError::into_inner) = None;
}

/// Pick one key at random from the list `select` returns.
pub(crate) fn pick(select: impl FnOnce(&FeeRecipients) -> &[Pubkey]) -> Pubkey {
    let installed = INSTALLED.read().unwrap_or_else(PoisonError::into_inner);
    *select(current(&installed))
        .choose(&mut rand::rng())
        .expect("a FeeRecipients list is never empty")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> Pubkey {
        Pubkey::new_from_array([byte; 32])
    }

    #[test]
    fn new_drops_all_zero_keys() {
        let zero = Pubkey::default();
        let lists =
            FeeRecipients::new(&[zero, key(1), zero], &[key(2)], &[key(3), zero, key(4)]).unwrap();
        assert_eq!(lists.protocol(), [key(1)]);
        assert_eq!(lists.reserved(), [key(2)]);
        assert_eq!(lists.buyback(), [key(3), key(4)]);
    }

    #[test]
    fn new_refuses_a_list_with_no_usable_key() {
        let zero = Pubkey::default();
        let full = [key(1)];
        for (protocol, reserved, buyback, name) in [
            (&[][..], &full[..], &full[..], "protocol"),
            (&full[..], &[zero, zero][..], &full[..], "reserved"),
            (&full[..], &full[..], &[zero][..], "buyback"),
        ] {
            let err = FeeRecipients::new(protocol, reserved, buyback).expect_err(name);
            assert!(err.to_string().contains(name), "{err}");
        }
    }

    #[test]
    fn for_pool_selects_the_reserved_list_only_in_mayhem_mode() {
        let lists = FeeRecipients::new(&[key(1)], &[key(2)], &[key(3)]).unwrap();
        assert_eq!(lists.for_pool(false), [key(1)]);
        assert_eq!(lists.for_pool(true), [key(2)]);
    }

    #[test]
    fn the_compiled_in_lists_pass_the_same_checks_as_live_ones() {
        let compiled = FeeRecipients::compiled_in();
        let checked = FeeRecipients::new(
            &PROTOCOL_FEE_RECIPIENTS,
            &RESERVED_FEE_RECIPIENTS,
            &BUYBACK_FEE_RECIPIENTS,
        )
        .expect("no compiled-in list is empty");
        assert_eq!(compiled, checked, "a compiled-in list has an all-zero key");
    }
}
