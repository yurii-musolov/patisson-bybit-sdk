//! Position arithmetic at a given mark price, for linear (USDT / USDC
//! settled) and inverse (coin settled) contracts.
//!
//! Bybit values positions at the mark price: the `unrealized_pnl` functions
//! reproduce `unrealisedPnl` of `GET /v5/position/list`. A position is a
//! [`Side`] and a non-negative `size`, as Bybit reports it.
//! [`linear_available_balance_change`] and
//! [`inverse_available_balance_change`] move an available balance read over
//! REST along with the mark price, so it can stay current between REST
//! snapshots without a request per price tick:
//!
//! ```
//! use bybit::{Side, margin::linear_available_balance_change};
//! use rust_decimal::dec;
//!
//! // Snapshot: 1000 USDT available, a 0.5 BTC long at 20x, mark 60000.
//! let available = dec!(1000);
//! // The mark moves to 60100: +50 unrealized PnL, +2.5 initial margin.
//! let now = available
//!     + linear_available_balance_change(Side::Buy, dec!(0.5), dec!(20), dec!(60000), dec!(60100));
//! assert_eq!(now, dec!(1047.5));
//! ```
//!
//! The estimate covers what follows the mark price: unrealized PnL and the
//! initial margin of positions. It does not model the margin of open orders,
//! the closing fee Bybit adds to a position's initial margin, or the
//! collateral value ratios of a unified account holding several coins. Read
//! the balance over REST again whenever the account changes (an order, a
//! fill, a transfer, a leverage change) and from time to time.

use rust_decimal::Decimal;

use crate::Side;

fn signed(side: Side, size: Decimal) -> Decimal {
    match side {
        Side::Buy => size,
        Side::Sell => -size,
    }
}

/// Unrealized PnL of a linear position at `mark_price`, in its settle coin:
/// `size × (mark_price − avg_price)` for a long, the opposite for a short.
///
/// ```
/// use bybit::{Side, margin::linear_unrealized_pnl};
/// use rust_decimal::dec;
///
/// assert_eq!(linear_unrealized_pnl(Side::Buy, dec!(0.5), dec!(60000), dec!(61000)), dec!(500));
/// assert_eq!(linear_unrealized_pnl(Side::Sell, dec!(0.5), dec!(60000), dec!(61000)), dec!(-500));
/// ```
pub fn linear_unrealized_pnl(
    side: Side,
    size: Decimal,
    avg_price: Decimal,
    mark_price: Decimal,
) -> Decimal {
    signed(side, size) * (mark_price - avg_price)
}

/// Initial margin a linear position needs at `mark_price` and `leverage`:
/// `size × mark_price / leverage`, without the closing fee Bybit's
/// `positionIM` also reserves. Zero for a `leverage` of 0, which Bybit never
/// reports.
///
/// ```
/// use bybit::margin::linear_initial_margin;
/// use rust_decimal::dec;
///
/// assert_eq!(linear_initial_margin(dec!(0.5), dec!(60000), dec!(20)), dec!(1500));
/// ```
pub fn linear_initial_margin(size: Decimal, mark_price: Decimal, leverage: Decimal) -> Decimal {
    if leverage.is_zero() {
        return Decimal::ZERO;
    }
    size * mark_price / leverage
}

/// How a cross-margin linear position changes its settle coin's available
/// balance when the mark price moves from `from_mark` to `to_mark`: the
/// change of its unrealized PnL minus the change of its
/// [`linear_initial_margin`].
///
/// Sum it over the account's cross positions settled in one coin and add it
/// to that coin's available balance read at `from_mark`. An isolated
/// position's PnL stays within its own margin: leave it out. See the
/// [module documentation](self) for what the estimate does not cover.
///
/// ```
/// use bybit::{Side, margin::linear_available_balance_change};
/// use rust_decimal::dec;
///
/// // A short gains as the price falls, and needs less margin.
/// assert_eq!(
///     linear_available_balance_change(Side::Sell, dec!(1), dec!(10), dec!(3000), dec!(2900)),
///     dec!(110)
/// );
/// ```
pub fn linear_available_balance_change(
    side: Side,
    size: Decimal,
    leverage: Decimal,
    from_mark: Decimal,
    to_mark: Decimal,
) -> Decimal {
    let pnl = signed(side, size) * (to_mark - from_mark);
    let margin = linear_initial_margin(size, to_mark, leverage)
        - linear_initial_margin(size, from_mark, leverage);
    pnl - margin
}

/// Unrealized PnL of an inverse position at `mark_price`, in its settle
/// coin: `size × (1 / avg_price − 1 / mark_price)` for a long (`size` in
/// contracts of 1 USD), the opposite for a short. Zero if either price is 0.
///
/// ```
/// use bybit::{Side, margin::inverse_unrealized_pnl};
/// use rust_decimal::dec;
///
/// // 30000 contracts long from 30000 to 60000: half a BTC (1/x is not exact
/// // in a decimal, so compare rounded, as Bybit reports it: 8 places).
/// let pnl = inverse_unrealized_pnl(Side::Buy, dec!(30000), dec!(30000), dec!(60000));
/// assert_eq!(pnl.round_dp(8), dec!(0.5));
/// ```
pub fn inverse_unrealized_pnl(
    side: Side,
    size: Decimal,
    avg_price: Decimal,
    mark_price: Decimal,
) -> Decimal {
    if avg_price.is_zero() || mark_price.is_zero() {
        return Decimal::ZERO;
    }
    signed(side, size) * (Decimal::ONE / avg_price - Decimal::ONE / mark_price)
}

/// Initial margin an inverse position needs at `mark_price` and `leverage`,
/// in its settle coin: `size / (mark_price × leverage)` (`size` in contracts
/// of 1 USD), without the closing fee Bybit's `positionIM` also reserves.
/// Zero for a `mark_price` or `leverage` of 0.
///
/// ```
/// use bybit::margin::inverse_initial_margin;
/// use rust_decimal::dec;
///
/// // 20000 contracts at 40000 and 10x: 0.05 BTC.
/// assert_eq!(inverse_initial_margin(dec!(20000), dec!(40000), dec!(10)), dec!(0.05));
/// ```
pub fn inverse_initial_margin(size: Decimal, mark_price: Decimal, leverage: Decimal) -> Decimal {
    let value = mark_price * leverage;
    if value.is_zero() {
        return Decimal::ZERO;
    }
    size / value
}

/// How a cross-margin inverse position changes its settle coin's available
/// balance when the mark price moves from `from_mark` to `to_mark`: the
/// change of its unrealized PnL minus the change of its
/// [`inverse_initial_margin`], in the settle coin. Use it like
/// [`linear_available_balance_change`].
///
/// ```
/// use bybit::{Side, margin::inverse_available_balance_change};
/// use rust_decimal::dec;
///
/// // 20000 contracts long at 10x, 40000 -> 50000: +0.1 BTC PnL, and the
/// // margin falls from 0.05 to 0.04 BTC.
/// assert_eq!(
///     inverse_available_balance_change(Side::Buy, dec!(20000), dec!(10), dec!(40000), dec!(50000)),
///     dec!(0.11)
/// );
/// ```
pub fn inverse_available_balance_change(
    side: Side,
    size: Decimal,
    leverage: Decimal,
    from_mark: Decimal,
    to_mark: Decimal,
) -> Decimal {
    let pnl = inverse_unrealized_pnl(side, size, from_mark, to_mark);
    let margin = inverse_initial_margin(size, to_mark, leverage)
        - inverse_initial_margin(size, from_mark, leverage);
    pnl - margin
}

#[cfg(test)]
mod tests {
    use rust_decimal::dec;

    use super::*;

    #[test]
    fn linear_pnl_follows_the_side() {
        assert_eq!(
            linear_unrealized_pnl(Side::Buy, dec!(2), dec!(100), dec!(110)),
            dec!(20)
        );
        assert_eq!(
            linear_unrealized_pnl(Side::Sell, dec!(2), dec!(100), dec!(110)),
            dec!(-20)
        );
    }

    #[test]
    fn inverse_pnl_matches_the_position_list_example() {
        // `/v5/position/list` documentation example
        // (tests/fixtures/docs/position_info.json): BTCUSD, Sell 300,
        // avgPrice 27464.50441675, markPrice 28224.50, unrealisedPnl
        // -0.00029413.
        let pnl =
            inverse_unrealized_pnl(Side::Sell, dec!(300), dec!(27464.50441675), dec!(28224.50));
        assert_eq!(pnl.round_dp(8), dec!(-0.00029413));
    }

    #[test]
    fn inverse_pnl_of_a_zero_price_is_zero() {
        assert_eq!(
            inverse_unrealized_pnl(Side::Buy, dec!(1), Decimal::ZERO, dec!(100)),
            Decimal::ZERO
        );
    }

    #[test]
    fn zero_leverage_needs_no_margin() {
        assert_eq!(
            linear_initial_margin(dec!(1), dec!(100), Decimal::ZERO),
            Decimal::ZERO
        );
    }

    #[test]
    fn available_balance_change_is_pnl_change_minus_margin_change() {
        // Long 0.5 at 20x, mark 60000 -> 59000: -500 PnL, -25 margin.
        assert_eq!(
            linear_available_balance_change(
                Side::Buy,
                dec!(0.5),
                dec!(20),
                dec!(60000),
                dec!(59000)
            ),
            dec!(-475)
        );
    }

    #[test]
    fn available_balance_changes_add_up() {
        let change =
            |from, to| linear_available_balance_change(Side::Sell, dec!(3), dec!(5), from, to);
        assert_eq!(
            change(dec!(100), dec!(104)) + change(dec!(104), dec!(97)),
            change(dec!(100), dec!(97))
        );
    }

    #[test]
    fn inverse_initial_margin_of_a_zero_price_or_leverage_is_zero() {
        assert_eq!(
            inverse_initial_margin(dec!(100), Decimal::ZERO, dec!(10)),
            Decimal::ZERO
        );
        assert_eq!(
            inverse_initial_margin(dec!(100), dec!(100), Decimal::ZERO),
            Decimal::ZERO
        );
    }

    #[test]
    fn inverse_available_balance_changes_add_up() {
        let change =
            |from, to| inverse_available_balance_change(Side::Sell, dec!(1000), dec!(5), from, to);
        let whole = change(dec!(100), dec!(80));
        let parts = change(dec!(100), dec!(90)) + change(dec!(90), dec!(80));
        assert_eq!(whole.round_dp(12), parts.round_dp(12));
        // A short gains as the price falls.
        assert!(whole.is_sign_positive());
    }
}
