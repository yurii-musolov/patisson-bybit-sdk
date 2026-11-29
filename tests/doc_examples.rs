//! Response examples from the official Bybit V5 API documentation
//! (`bybit-exchange/docs`, branch `master`, 2026-11-26), parsed with the SDK
//! types. Each example must deserialize without error and without silently
//! ignoring any field, so a model that drifts from the docs fails here
//! instead of losing data at runtime.
//!
//! The fixtures in `tests/fixtures/docs/` are the documentation examples
//! as published, with one fix: the Get Position Info example spells
//! `mmrSysUpdateTime`, while its parameter table (and the live API) use
//! `mmrSysUpdatedTime`.

use bybit::{
    http::{
        AccountInfo, CoinInfoResult, CursorPagination, InstrumentsInfo, List, Position, Resp,
        WalletBalance,
    },
    ws::{IncomingMessage, TopicMessage},
};
use serde::de::DeserializeOwned;

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/docs/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// Deserialize `name` as `T`, failing on errors and on ignored fields.
fn parse<T: DeserializeOwned>(name: &str) -> T {
    let json = fixture(name);
    let (value, ignored) =
        bybit::__private::unmodelled_fields(&json).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert!(
        ignored.is_empty(),
        "{name}: fields not modelled: {ignored:?}"
    );
    value
}

#[test]
fn rest_responses_match_the_documentation() {
    parse::<Resp<AccountInfo>>("account_info.json");
    parse::<Resp<List<WalletBalance>>>("wallet_balance.json");
    parse::<Resp<CoinInfoResult>>("coin_info.json");
    parse::<Resp<CursorPagination<Position>>>("position_info.json");
}

#[test]
fn instruments_info_matches_the_documentation() {
    let linear = parse::<Resp<InstrumentsInfo>>("instruments_info_linear.json");
    let InstrumentsInfo::Linear { list, .. } = linear.result else {
        panic!("not a linear list");
    };
    assert!(list[0].symbol_id.is_some());
    assert!(list[0].tags.is_empty());

    let pre_listing = parse::<Resp<InstrumentsInfo>>("instruments_info_linear_pre_listing.json");
    let InstrumentsInfo::Linear { list, .. } = pre_listing.result else {
        panic!("not a linear list");
    };
    assert!(list[0].is_pre_listing);
    assert!(list[0].pre_listing_info.is_some());

    parse::<Resp<InstrumentsInfo>>("instruments_info_option.json");

    let spot = parse::<Resp<InstrumentsInfo>>("instruments_info_spot.json");
    let InstrumentsInfo::Spot { list, .. } = spot.result else {
        panic!("not a spot list");
    };
    assert!(list[0].lot_size_filter.max_limit_order_qty.is_some());
    assert!(list[0].lot_size_filter.max_market_order_qty.is_some());
}

#[test]
fn private_stream_messages_match_the_documentation() {
    let parse_topic = |name: &str| match parse::<IncomingMessage>(name) {
        IncomingMessage::Topic(topic) => topic,
        other => panic!("{name}: not a private topic message: {other:?}"),
    };

    assert!(matches!(
        parse_topic("ws_execution.json"),
        TopicMessage::Execution(_)
    ));
    assert!(matches!(
        parse_topic("ws_wallet.json"),
        TopicMessage::Wallet(_)
    ));
    let TopicMessage::Position(position) = parse_topic("ws_position.json") else {
        panic!("not a position message");
    };
    assert!(position.data[0].break_even_price.is_some());

    // The fast path agrees with the untagged impl.
    for name in ["ws_execution.json", "ws_position.json", "ws_wallet.json"] {
        let json = fixture(name);
        let fast = IncomingMessage::from_json(&json).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(fast, parse::<IncomingMessage>(name), "{name}");
    }
}
