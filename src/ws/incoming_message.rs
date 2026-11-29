use std::{borrow::Cow, collections::HashMap};

use crate::{
    AccountType, AdlRankIndicator, CancelType, Category, CreateType, ExecType, ExtraFeeType,
    ExtraSubFeeType, Interval, OcoTriggerBy, OrderStatus, OrderType, PlaceType, PositionIdx,
    PositionStatus, RejectReason, Side, SlippageToleranceType, SmpType, StopOrderType,
    TickDirection, TimeInForce, Timestamp, Topic, TpslMode, TriggerBy, TriggerDirection,
    http::{OrderbookLevel, WalletCoin},
    serde::{deserialize_json, hash_map, peek_json},
    serde::{
        empty_string_as_none, empty_string_or_vec, int_to_bool, option_timestamp_or_datetime,
        string_to_bool, string_to_option_bool,
    },
};

use rust_decimal::{Decimal, serde::str_option::deserialize as option_decimal};
use serde::Deserialize;
use serde_aux::prelude::{
    deserialize_number_from_string as number,
    deserialize_option_number_from_string as option_number,
};

/// A message from a Bybit stream; parse it with [`IncomingMessage::from_json`].
#[derive(PartialEq, Debug)]
pub enum IncomingMessage {
    /// Reply to a command (`subscribe`, `auth`, heartbeat, ...).
    Command(CommandMsg),
    /// Reply of the order entry stream (`/v5/trade`): `auth`, `order.*`.
    TradeReply(Box<TradeReply>),
    // TickerMsg is 584 bytes (TickerDeltaMsg alone is 528 bytes — 24 optional Decimals × 16 bytes
    // each, plus TickerSnapshotMsg at 448 bytes). Without Box the entire IncomingMessage enum
    // would be 584 bytes on every allocation, including the tiny Command/Trade/Topic variants that
    // flow through the mpsc channel far more frequently. Box keeps IncomingMessage at 104 bytes.
    /// Ticker (`tickers.*`).
    Ticker(Box<TickerMsg>),
    /// Public trades (`publicTrade.*`).
    Trade(TradeMsg),
    /// Klines (`kline.*`).
    KLine(KLineMsg),
    /// Order book (`orderbook.*`).
    Orderbook(OrderbookMsg),
    /// Liquidations (`allLiquidation.*`).
    AllLiquidation(AllLiquidationMsg),
    /// Private stream data (orders, positions, executions, wallet, ...).
    Topic(TopicMessage),
    /// Reply of the option and spread public streams to `subscribe` and
    /// `unsubscribe` (`"type": "COMMAND_RESP"`, no `op`).
    CommandResp(CommandResp),
}
crate::serde::untagged!(IncomingMessage {
    Command(CommandMsg) if "op",
    TradeReply(Box<TradeReply>) if "retCode",
    Ticker(Box<TickerMsg>) if "topic",
    Trade(TradeMsg) if "topic",
    KLine(KLineMsg) if "topic",
    Orderbook(OrderbookMsg) if "topic",
    AllLiquidation(AllLiquidationMsg) if "topic",
    Topic(TopicMessage) if "topic",
    CommandResp(CommandResp) if "success",
});

/// The fields needed to pick the message type; everything else is skipped.
#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow, default)]
    op: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    topic: Option<Cow<'a, str>>,
    #[serde(borrow, default, rename = "type")]
    kind: Option<Cow<'a, str>>,
    /// Present only in replies of the order entry stream.
    #[serde(default, rename = "retCode")]
    ret_code: Option<i64>,
}

/// Fields shared by public stream messages. Deserializing into this plain
/// struct (instead of the `#[serde(tag = "type")]` enums) keeps the path to a
/// bad field in the error, e.g. `data.b[0]`.
#[derive(Deserialize)]
struct Frame<D> {
    #[serde(default, deserialize_with = "empty_string_as_none")]
    id: Option<String>,
    topic: Topic,
    /// `snapshot`/`delta`, already read from the [`Envelope`].
    #[serde(default, rename = "type")]
    _kind: Option<String>,
    #[serde(default, deserialize_with = "option_number")]
    cs: Option<u64>,
    ts: Timestamp,
    data: D,
}

/// A private stream message as [`PrivateMsg`] plus its `topic`, which
/// `from_json` has already read (it names the [`TopicMessage`] variant).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrivateFrame<T> {
    #[serde(rename = "topic")]
    _topic: String,
    #[serde(default)]
    id: String,
    creation_time: Timestamp,
    data: T,
}

impl<T> PrivateFrame<T> {
    fn parse(json: &str) -> Result<PrivateMsg<T>, serde_path_to_error::Error<serde_json::Error>>
    where
        T: for<'de> Deserialize<'de>,
    {
        deserialize_json::<Self>(json).map(|f| PrivateMsg {
            id: f.id,
            creation_time: f.creation_time,
            data: f.data,
        })
    }
}

/// [`Frame`] of the order book stream, which also carries `cts`.
#[derive(Deserialize)]
struct BookFrame {
    #[serde(default, deserialize_with = "empty_string_as_none")]
    id: Option<String>,
    topic: Topic,
    /// `snapshot`/`delta`, already read from the [`Envelope`].
    #[serde(default, rename = "type")]
    _kind: Option<String>,
    ts: Timestamp,
    data: OrderbookDataMsg,
    cts: Timestamp,
}

impl IncomingMessage {
    /// Parse a WebSocket text frame.
    ///
    /// Prefer this over the `Deserialize` impl (which is untagged and tries
    /// every variant in turn): the `op`/`topic`
    /// fields are read first and only the matching type is deserialized, so
    /// errors point at the offending field (e.g. `data.b[0]`) and topics with
    /// a category suffix such as `order.linear` are recognized.
    pub fn from_json(json: &str) -> Result<Self, serde_path_to_error::Error<serde_json::Error>> {
        let envelope: Envelope = peek_json(json)?;

        if let Some(op) = &envelope.op {
            // The order entry stream replies with `retCode`/`retMsg`; its
            // heartbeat replies are still parsed as `CommandMsg`.
            if envelope.ret_code.is_some() && op != "pong" && op != "ping" {
                return deserialize_json(json).map(|reply| Self::TradeReply(Box::new(reply)));
            }
            return deserialize_json(json).map(Self::Command);
        }
        let Some(topic) = envelope.topic else {
            if envelope.kind.as_deref() == Some("COMMAND_RESP") {
                return deserialize_json(json).map(Self::CommandResp);
            }
            return deserialize_json(json);
        };
        let (kind, rest) = topic.split_once('.').unwrap_or((&topic, ""));

        match kind {
            "tickers" => match envelope.kind.as_deref() {
                Some("snapshot") => deserialize_json::<Frame<TickerSnapshot>>(json).map(|f| {
                    Self::Ticker(Box::new(TickerMsg::Snapshot {
                        topic: f.topic,
                        id: f.id,
                        cs: f.cs,
                        ts: f.ts,
                        data: f.data,
                    }))
                }),
                Some("delta") => deserialize_json::<Frame<TickerDeltaMsg>>(json).map(|f| {
                    Self::Ticker(Box::new(TickerMsg::Delta {
                        topic: f.topic,
                        cs: f.cs,
                        ts: f.ts,
                        data: f.data,
                    }))
                }),
                _ => deserialize_json(json).map(|msg| Self::Ticker(Box::new(msg))),
            },
            "publicTrade" => match envelope.kind.as_deref() {
                Some("snapshot") => {
                    deserialize_json::<Frame<Vec<TradeSnapshotMsg>>>(json).map(|f| {
                        Self::Trade(TradeMsg::Snapshot {
                            id: f.id,
                            topic: f.topic,
                            ts: f.ts,
                            data: f.data,
                        })
                    })
                }
                _ => deserialize_json(json).map(Self::Trade),
            },
            "kline" => match envelope.kind.as_deref() {
                Some("snapshot") => {
                    deserialize_json::<Frame<Vec<KLineSnapshotMsg>>>(json).map(|f| {
                        Self::KLine(KLineMsg::Snapshot {
                            topic: f.topic,
                            ts: f.ts,
                            data: f.data,
                        })
                    })
                }
                _ => deserialize_json(json).map(Self::KLine),
            },
            "orderbook" => {
                let book = |f: BookFrame| (f.id, f.topic, f.ts, f.data, f.cts);
                match envelope.kind.as_deref() {
                    Some("snapshot") => deserialize_json::<BookFrame>(json).map(book).map(
                        |(id, topic, ts, data, cts)| {
                            Self::Orderbook(OrderbookMsg::Snapshot {
                                id,
                                topic,
                                ts,
                                data,
                                cts,
                            })
                        },
                    ),
                    Some("delta") => deserialize_json::<BookFrame>(json).map(book).map(
                        |(id, topic, ts, data, cts)| {
                            Self::Orderbook(OrderbookMsg::Delta {
                                id,
                                topic,
                                ts,
                                data,
                                cts,
                            })
                        },
                    ),
                    _ => deserialize_json(json).map(Self::Orderbook),
                }
            }
            "allLiquidation" => match envelope.kind.as_deref() {
                Some("snapshot") => deserialize_json::<Frame<Vec<AllLiquidationSnapshotMsg>>>(json)
                    .map(|f| {
                        Self::AllLiquidation(AllLiquidationMsg::Snapshot {
                            topic: f.topic,
                            ts: f.ts,
                            data: f.data,
                        })
                    }),
                _ => deserialize_json(json).map(Self::AllLiquidation),
            },
            "order" => PrivateFrame::parse(json)
                .map(TopicMessage::Order)
                .map(Self::Topic),
            "position" => PrivateFrame::parse(json)
                .map(TopicMessage::Position)
                .map(Self::Topic),
            "wallet" => PrivateFrame::parse(json)
                .map(TopicMessage::Wallet)
                .map(Self::Topic),
            "execution" if rest == "fast" || rest.starts_with("fast.") => PrivateFrame::parse(json)
                .map(TopicMessage::FastExecution)
                .map(Self::Topic),
            "execution" => PrivateFrame::parse(json)
                .map(TopicMessage::Execution)
                .map(Self::Topic),
            "fastExecution" => PrivateFrame::parse(json)
                .map(TopicMessage::FastExecution)
                .map(Self::Topic),
            "greeks" => PrivateFrame::parse(json)
                .map(TopicMessage::Greeks)
                .map(Self::Topic),
            "dcp" => PrivateFrame::parse(json)
                .map(TopicMessage::Dcp)
                .map(Self::Topic),
            // Unknown topic: let the untagged impl produce the error.
            _ => deserialize_json(json),
        }
    }

    /// A heartbeat reply in the `pong` form (private and option/spread public streams).
    pub fn is_pong(&self) -> bool {
        matches!(self, IncomingMessage::Command(CommandMsg::Pong { .. }))
    }
    /// A heartbeat reply in the `ping` form (spot and linear/inverse public streams).
    pub fn is_ping(&self) -> bool {
        matches!(self, IncomingMessage::Command(CommandMsg::Ping { .. }))
    }
}

/// Reply of the order entry stream (`/v5/trade`).
///
/// Usually consumed by [`TradeClient`](crate::ws::TradeClient), which matches
/// replies to requests by `req_id`.
#[derive(PartialEq, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TradeReply {
    /// `reqId` of the request, if it had one.
    #[serde(default)]
    pub req_id: Option<String>,
    /// 0 on success (see [`ret_code`](crate::ret_code)).
    pub ret_code: i64,
    /// Error message, `OK` on success.
    #[serde(default)]
    pub ret_msg: String,
    /// `auth`, `order.create`, `order.amend`, `order.cancel` or a `*-batch` op.
    pub op: String,
    /// Business data: the same as `result` of the REST endpoint.
    #[serde(default)]
    pub data: Option<serde_json::Value>,
    /// Per-item results of batch requests.
    #[serde(default)]
    pub ret_ext_info: Option<serde_json::Value>,
    /// Rate limit headers of this op.
    #[serde(default)]
    pub header: Option<TradeReplyHeader>,
    /// Connection id.
    #[serde(default)]
    pub conn_id: Option<String>,
}

/// `header` of a [`TradeReply`]: the rate limit status of the op.
#[derive(PartialEq, Deserialize, Debug, Clone)]
pub struct TradeReplyHeader {
    /// `X-Bapi-Limit`: the limit of this op.
    #[serde(rename = "X-Bapi-Limit", default, deserialize_with = "option_number")]
    pub limit: Option<u64>,
    /// `X-Bapi-Limit-Status`: remaining requests in the current window.
    #[serde(
        rename = "X-Bapi-Limit-Status",
        default,
        deserialize_with = "option_number"
    )]
    pub limit_status: Option<u64>,
    /// `X-Bapi-Limit-Reset-Timestamp`, milliseconds.
    #[serde(
        rename = "X-Bapi-Limit-Reset-Timestamp",
        default,
        deserialize_with = "option_number"
    )]
    pub limit_reset_timestamp: Option<Timestamp>,
    /// Trace id, useful when contacting Bybit support.
    #[serde(rename = "Traceid", default)]
    pub trace_id: Option<String>,
    /// Server time, milliseconds.
    #[serde(rename = "Timenow", default, deserialize_with = "option_number")]
    pub time_now: Option<Timestamp>,
}

/// Reply of the option and spread public streams to `subscribe` and
/// `unsubscribe`. Unlike [`CommandMsg`] it carries no `op`, and it lists the
/// topics that succeeded and failed.
#[derive(PartialEq, Deserialize, Debug)]
pub struct CommandResp {
    /// Whether the request succeeded.
    pub success: bool,
    /// Connection id.
    #[serde(default, alias = "connId")]
    pub conn_id: Option<String>,
    /// `req_id` of the request, if the reply carries it.
    #[serde(default, alias = "reqId", deserialize_with = "empty_string_as_none")]
    pub req_id: Option<String>,
    /// Result message, e.g. an error description.
    #[serde(default, alias = "retMsg", deserialize_with = "empty_string_as_none")]
    pub ret_msg: Option<String>,
    /// Topics that succeeded and failed.
    pub data: CommandRespData,
    /// Always `COMMAND_RESP`.
    #[serde(rename = "type")]
    pub kind: String,
}

/// `data` of a [`CommandResp`].
#[derive(PartialEq, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CommandRespData {
    /// Topics that could not be (un)subscribed.
    #[serde(default)]
    pub fail_topics: Vec<String>,
    /// Topics that were (un)subscribed.
    #[serde(default)]
    pub success_topics: Vec<String>,
}

crate::serde::internally_tagged! {
    tag = "op", remote = "CommandMsg";
    /// Reply of a public or private stream to a command.
    #[derive(PartialEq, Debug)]
    pub enum CommandMsg {
        /// Reply to `subscribe`.
        #[serde(rename = "subscribe")]
        Subscribe {
            /// `req_id` of the request, if it had one.
            #[serde(default, deserialize_with = "empty_string_as_none")]
            req_id: Option<String>,
            /// Result message, e.g. an error description.
            #[serde(default, deserialize_with = "empty_string_as_none")]
            ret_msg: Option<String>,
            /// Connection id.
            conn_id: String,
            /// Whether the request succeeded.
            success: bool,
        },
        /// Reply to `unsubscribe`.
        #[serde(rename = "unsubscribe")]
        Unsubscribe {
            /// `req_id` of the request, if it had one.
            #[serde(default, deserialize_with = "empty_string_as_none")]
            req_id: Option<String>,
            /// Result message, e.g. an error description.
            #[serde(default, deserialize_with = "empty_string_as_none")]
            ret_msg: Option<String>,
            /// Connection id.
            conn_id: String,
            /// Whether the request succeeded.
            success: bool,
        },
        /// Reply to `auth`.
        #[serde(rename = "auth")]
        Auth {
            /// `req_id` of the request, if it had one.
            #[serde(default, deserialize_with = "empty_string_as_none")]
            req_id: Option<String>,
            /// Result message, e.g. an error description.
            #[serde(default, deserialize_with = "empty_string_as_none")]
            ret_msg: Option<String>,
            /// Connection id.
            conn_id: String,
            /// Whether the request succeeded.
            success: bool,
        },
        /// Heartbeat reply. Its shape differs per stream (option and spread
        /// public streams send neither `conn_id` nor `success`), so every field
        /// is optional.
        #[serde(rename = "pong")]
        Pong {
            /// `req_id` of the request, if it had one.
            #[serde(default, alias = "reqId", deserialize_with = "empty_string_as_none")]
            req_id: Option<String>,
            /// Result code (order entry stream).
            #[serde(default, rename = "retCode")]
            ret_code: Option<i64>,
            /// Result message, e.g. an error description.
            #[serde(default, alias = "retMsg", deserialize_with = "empty_string_as_none")]
            ret_msg: Option<String>,
            /// Connection id.
            #[serde(default, alias = "connId")]
            conn_id: Option<String>,
            /// Arguments, e.g. the server timestamp of a heartbeat reply.
            #[serde(default)]
            args: Option<Vec<String>>,
            /// Whether the request succeeded.
            #[serde(default)]
            success: Option<bool>,
            /// The server timestamp of a heartbeat reply (order entry stream).
            #[serde(default)]
            data: Option<Vec<String>>,
        },
        /// Heartbeat reply of spot and linear/inverse public streams
        /// (`"op": "ping", "ret_msg": "pong"`).
        #[serde(rename = "ping")]
        Ping {
            /// `req_id` of the request, if it had one.
            #[serde(default, alias = "reqId", deserialize_with = "empty_string_as_none")]
            req_id: Option<String>,
            /// Result message, e.g. an error description.
            #[serde(default, deserialize_with = "empty_string_as_none")]
            ret_msg: Option<String>,
            /// Connection id.
            #[serde(default, alias = "connId")]
            conn_id: Option<String>,
            /// Arguments, e.g. the server timestamp of a heartbeat reply.
            #[serde(default)]
            args: Option<Vec<String>>,
            /// Whether the request succeeded.
            #[serde(default)]
            success: Option<bool>,
        },
    }
}

crate::serde::internally_tagged! {
    tag = "type", remote = "TickerMsg";
    /// `from_json` parses this message through a plain struct (see `Frame`) so
    /// that errors keep the field path; the `Deserialize` impl is the fallback.
    #[derive(PartialEq, Debug)]
    pub enum TickerMsg {
        /// Full ticker.
        #[serde(rename = "snapshot")]
        Snapshot {
            /// Topic of the message.
            topic: Topic,
            /// Message ID (option stream).
            #[serde(default, deserialize_with = "empty_string_as_none")]
            id: Option<String>,
            /// Cross sequence.
            #[serde(default, deserialize_with = "option_number")]
            cs: Option<u64>,
            /// Time the system generated the data, milliseconds.
            ts: Timestamp,
            /// Message data.
            data: TickerSnapshot,
        },
        /// Changed fields only.
        #[serde(rename = "delta")]
        Delta {
            /// Topic of the message.
            topic: Topic,
            /// Cross sequence.
            #[serde(default, deserialize_with = "option_number")]
            cs: Option<u64>,
            /// Time the system generated the data, milliseconds.
            ts: Timestamp,
            /// Message data.
            data: TickerDeltaMsg,
        },
    }
}

/// Full ticker of a linear or inverse contract.
#[derive(PartialEq, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TickerSnapshotMsg {
    /// Symbol name.
    pub symbol: String,
    /// Direction of the last price change.
    pub tick_direction: TickDirection,
    /// Last traded price.
    pub last_price: Decimal,
    /// Estimated open price (pre-market contracts).
    #[serde(default, deserialize_with = "option_decimal")]
    pub pre_open_price: Option<Decimal>,
    /// Estimated open quantity (pre-market contracts).
    #[serde(default, deserialize_with = "option_decimal")]
    pub pre_qty: Option<Decimal>,
    /// Current phase (pre-market contracts).
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub cur_pre_listing_phase: Option<String>,
    /// Price 24 hours ago.
    pub prev_price24h: Decimal,
    /// Price change over 24 hours, as a ratio (0.01 = 1%).
    pub price24h_pcnt: Decimal,
    /// Highest price in the last 24 hours.
    pub high_price24h: Decimal,
    /// Lowest price in the last 24 hours.
    pub low_price24h: Decimal,
    /// Price an hour ago.
    pub prev_price1h: Decimal,
    /// Mark price.
    pub mark_price: Decimal,
    /// Index price.
    pub index_price: Decimal,
    /// Open interest size.
    pub open_interest: Decimal,
    /// Open interest value.
    pub open_interest_value: Decimal,
    /// Turnover over 24 hours.
    pub turnover24h: Decimal,
    /// Volume over 24 hours.
    pub volume24h: Decimal,
    /// Funding rate; `None` for futures (Bybit sends `""`).
    #[serde(default, deserialize_with = "option_decimal")]
    pub funding_rate: Option<Decimal>,
    /// Next funding time, milliseconds; 0 for futures (Bybit sends `""`).
    #[serde(default, deserialize_with = "crate::serde::timestamp_or_zero")]
    pub next_funding_time: Timestamp,
    /// Best bid price.
    pub bid1_price: Decimal,
    /// Best bid size.
    pub bid1_size: Decimal,
    /// Best ask price.
    pub ask1_price: Decimal,
    /// Best ask size.
    pub ask1_size: Decimal,
    /// Delivery time, milliseconds (futures).
    #[serde(default, deserialize_with = "option_timestamp_or_datetime")]
    pub delivery_time: Option<Timestamp>,
    /// Basis rate (futures).
    #[serde(default, deserialize_with = "option_decimal")]
    pub basis_rate: Option<Decimal>,
    /// Delivery fee rate (futures).
    #[serde(default, deserialize_with = "option_decimal")]
    pub delivery_fee_rate: Option<Decimal>,
    /// Predicted delivery price (futures).
    #[serde(default, deserialize_with = "option_decimal")]
    pub predicted_delivery_price: Option<Decimal>,
    /// Open interest size (single side).
    #[serde(default, deserialize_with = "option_decimal")]
    pub single_open_interest: Option<Decimal>,
    /// Open interest value (single side).
    #[serde(default, deserialize_with = "option_decimal")]
    pub single_open_interest_value: Option<Decimal>,
    /// Funding interval, hours (perpetuals).
    #[serde(default, deserialize_with = "option_number")]
    pub funding_interval_hour: Option<u32>,
    /// Upper and lower limit of the funding rate (perpetuals).
    #[serde(default, deserialize_with = "option_decimal")]
    pub funding_cap: Option<Decimal>,
    /// Annual basis rate (futures).
    #[serde(default, deserialize_with = "option_decimal")]
    pub basis_rate_year: Option<Decimal>,
    /// Basis (futures).
    #[serde(default, deserialize_with = "option_decimal")]
    pub basis: Option<Decimal>,
}

/// `data` of a ticker snapshot. Its shape depends on the stream: linear and
/// inverse contracts, options and spot each send their own fields.
#[derive(PartialEq, Debug)]
pub enum TickerSnapshot {
    /// Linear or inverse contract (has `tickDirection`).
    Linear(TickerSnapshotMsg),
    /// Option (has `underlyingPrice`).
    Option(OptionTickerMsg),
    /// Spot.
    Spot(SpotTickerMsg),
}
impl<'de> Deserialize<'de> for TickerSnapshot {
    /// The variant is chosen by its keys (`tickDirection`: linear/inverse,
    /// `underlyingPrice`: option, otherwise spot), so a parse error is
    /// reported as such instead of falling through to another variant.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use crate::serde::{RawObject, variant};
        use serde::de::Error as _;

        let raw = <Box<serde_json::value::RawValue>>::deserialize(deserializer)?;
        let object =
            RawObject::parse(&raw).ok_or_else(|| D::Error::custom("expected an object"))?;
        let owner = std::any::type_name::<Self>();
        if object.has("tickDirection") {
            variant(owner, "linear", raw.get()).map(Self::Linear)
        } else if object.has("underlyingPrice") {
            variant(owner, "option", raw.get()).map(Self::Option)
        } else {
            variant(owner, "spot", raw.get()).map(Self::Spot)
        }
        .map_err(D::Error::custom)
    }
}

/// Ticker of an option (`tickers.*` on the option stream).
#[derive(PartialEq, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct OptionTickerMsg {
    /// Symbol name.
    pub symbol: String,
    /// Best bid price.
    pub bid_price: Decimal,
    /// Best bid size.
    pub bid_size: Decimal,
    /// Best bid IV.
    pub bid_iv: Decimal,
    /// Best ask price.
    pub ask_price: Decimal,
    /// Best ask size.
    pub ask_size: Decimal,
    /// Best ask IV.
    pub ask_iv: Decimal,
    /// Last price.
    pub last_price: Decimal,
    /// Highest price in the last 24 hours.
    pub high_price24h: Decimal,
    /// Lowest price in the last 24 hours.
    pub low_price24h: Decimal,
    /// Mark price.
    pub mark_price: Decimal,
    /// Index price.
    pub index_price: Decimal,
    /// Mark price IV.
    pub mark_price_iv: Decimal,
    /// Underlying price.
    pub underlying_price: Decimal,
    /// Open interest size.
    pub open_interest: Decimal,
    /// Turnover for 24h.
    pub turnover24h: Decimal,
    /// Volume for 24h.
    pub volume24h: Decimal,
    /// Total volume.
    pub total_volume: Decimal,
    /// Total turnover.
    pub total_turnover: Decimal,
    /// Delta.
    pub delta: Decimal,
    /// Gamma.
    pub gamma: Decimal,
    /// Vega.
    pub vega: Decimal,
    /// Theta.
    pub theta: Decimal,
    /// Predicted delivery price; set 30 minutes before delivery.
    #[serde(default, deserialize_with = "option_decimal")]
    pub predicted_delivery_price: Option<Decimal>,
    /// Change in the last 24 hours.
    pub change24h: Decimal,
}

/// Ticker of a spot pair (`tickers.*` on the spot stream).
#[derive(PartialEq, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SpotTickerMsg {
    /// Symbol name.
    pub symbol: String,
    /// Last price.
    pub last_price: Decimal,
    /// Highest price in the last 24 hours.
    pub high_price24h: Decimal,
    /// Lowest price in the last 24 hours.
    pub low_price24h: Decimal,
    /// Price 24 hours ago.
    pub prev_price24h: Decimal,
    /// Volume for 24h.
    pub volume24h: Decimal,
    /// Turnover for 24h.
    pub turnover24h: Decimal,
    /// Percentage change of the price relative to 24h ago.
    pub price24h_pcnt: Decimal,
    /// USD index price, used for the USD value of assets in the unified
    /// account; `None` for pairs without one.
    #[serde(default, deserialize_with = "option_decimal")]
    pub usd_index_price: Option<Decimal>,
}

/// Changed ticker fields of a symbol; unchanged fields are `None`.
#[derive(PartialEq, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TickerDeltaMsg {
    /// Symbol name.
    pub symbol: String,
    /// Direction of the last price change.
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub tick_direction: Option<TickDirection>,
    /// Last traded price.
    #[serde(default, deserialize_with = "option_decimal")]
    pub last_price: Option<Decimal>,
    /// Estimated open price (pre-market contracts).
    #[serde(default, deserialize_with = "option_decimal")]
    pub pre_open_price: Option<Decimal>,
    /// Estimated open quantity (pre-market contracts).
    #[serde(default, deserialize_with = "option_decimal")]
    pub pre_qty: Option<Decimal>,
    /// Current phase (pre-market contracts).
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub cur_pre_listing_phase: Option<String>,
    /// Price 24 hours ago.
    #[serde(default, deserialize_with = "option_decimal")]
    pub prev_price24h: Option<Decimal>,
    /// Price change over 24 hours, as a ratio (0.01 = 1%).
    #[serde(default, deserialize_with = "option_decimal")]
    pub price24h_pcnt: Option<Decimal>,
    /// Highest price in the last 24 hours.
    #[serde(default, deserialize_with = "option_decimal")]
    pub high_price24h: Option<Decimal>,
    /// Lowest price in the last 24 hours.
    #[serde(default, deserialize_with = "option_decimal")]
    pub low_price24h: Option<Decimal>,
    /// Price an hour ago.
    #[serde(default, deserialize_with = "option_decimal")]
    pub prev_price1h: Option<Decimal>,
    /// Mark price.
    #[serde(default, deserialize_with = "option_decimal")]
    pub mark_price: Option<Decimal>,
    /// Index price.
    #[serde(default, deserialize_with = "option_decimal")]
    pub index_price: Option<Decimal>,
    /// Open interest size.
    #[serde(default, deserialize_with = "option_decimal")]
    pub open_interest: Option<Decimal>,
    /// Open interest value.
    #[serde(default, deserialize_with = "option_decimal")]
    pub open_interest_value: Option<Decimal>,
    /// Turnover over 24 hours.
    #[serde(default, deserialize_with = "option_decimal")]
    pub turnover24h: Option<Decimal>,
    /// Volume over 24 hours.
    #[serde(default, deserialize_with = "option_decimal")]
    pub volume24h: Option<Decimal>,
    /// Funding rate.
    #[serde(default, deserialize_with = "option_decimal")]
    pub funding_rate: Option<Decimal>,
    /// Next funding time, milliseconds.
    #[serde(default, deserialize_with = "option_decimal")]
    pub next_funding_time: Option<Decimal>,
    /// Best bid price.
    #[serde(default, deserialize_with = "option_decimal")]
    pub bid1_price: Option<Decimal>,
    /// Best bid size.
    #[serde(default, deserialize_with = "option_decimal")]
    pub bid1_size: Option<Decimal>,
    /// Best ask price.
    #[serde(default, deserialize_with = "option_decimal")]
    pub ask1_price: Option<Decimal>,
    /// Best ask size.
    #[serde(default, deserialize_with = "option_decimal")]
    pub ask1_size: Option<Decimal>,
    /// Delivery time, milliseconds (futures).
    #[serde(default, deserialize_with = "option_timestamp_or_datetime")]
    pub delivery_time: Option<Timestamp>,
    /// Basis rate (futures).
    #[serde(default, deserialize_with = "option_decimal")]
    pub basis_rate: Option<Decimal>,
    /// Delivery fee rate (futures).
    #[serde(default, deserialize_with = "option_decimal")]
    pub delivery_fee_rate: Option<Decimal>,
    /// Predicted delivery price (futures).
    #[serde(default, deserialize_with = "option_decimal")]
    pub predicted_delivery_price: Option<Decimal>,
    /// Open interest size (single side).
    #[serde(default, deserialize_with = "option_decimal")]
    pub single_open_interest: Option<Decimal>,
    /// Open interest value (single side).
    #[serde(default, deserialize_with = "option_decimal")]
    pub single_open_interest_value: Option<Decimal>,
    /// Funding interval, hours (perpetuals).
    #[serde(default, deserialize_with = "option_number")]
    pub funding_interval_hour: Option<u32>,
    /// Upper and lower limit of the funding rate (perpetuals).
    #[serde(default, deserialize_with = "option_decimal")]
    pub funding_cap: Option<Decimal>,
    /// Annual basis rate (futures).
    #[serde(default, deserialize_with = "option_decimal")]
    pub basis_rate_year: Option<Decimal>,
    /// Basis (futures).
    #[serde(default, deserialize_with = "option_decimal")]
    pub basis: Option<Decimal>,
}

crate::serde::internally_tagged! {
    tag = "type", remote = "TradeMsg";
    /// `from_json` parses this message through a plain struct (see `Frame`) so
    /// that errors keep the field path; the `Deserialize` impl is the fallback.
    #[derive(PartialEq, Debug)]
    pub enum TradeMsg {
        /// New trades.
        #[serde(rename = "snapshot")]
        Snapshot {
            /// Message id.
            #[serde(default, deserialize_with = "empty_string_as_none")]
            id: Option<String>,
            /// Topic of the message.
            topic: Topic,
            /// Time the system generated the data, milliseconds.
            ts: Timestamp,
            /// Message data.
            data: Vec<TradeSnapshotMsg>,
        },
    }
}

/// A public trade.
#[derive(PartialEq, Deserialize, Debug)]
pub struct TradeSnapshotMsg {
    /// Trade time, milliseconds.
    #[serde(rename = "T")]
    pub time: Timestamp,
    /// Symbol name.
    #[serde(rename = "s")]
    pub symbol: String,
    /// Taker side.
    #[serde(rename = "S")]
    pub side: Side,
    /// Trade size.
    #[serde(rename = "v")]
    pub size: Decimal,
    /// Trade price.
    #[serde(rename = "p")]
    pub price: Decimal,
    /// Direction of the last price change; perpetuals and futures only.
    #[serde(rename = "L", default, deserialize_with = "empty_string_as_none")]
    pub tick_direction: Option<TickDirection>,
    /// Trade id.
    #[serde(rename = "i")]
    pub trade_id: String,
    /// Whether it is a block trade.
    #[serde(rename = "BT")]
    pub block_trade: bool,
    /// Whether it is an RPI (retail price improvement) trade.
    #[serde(rename = "RPI")]
    pub rpi_trade: Option<bool>,
    /// Mark price (options).
    #[serde(rename = "mP", default, deserialize_with = "empty_string_as_none")]
    pub mark_price: Option<String>,
    /// Index price (options).
    #[serde(rename = "iP", default, deserialize_with = "empty_string_as_none")]
    pub index_price: Option<String>,
    /// Mark implied volatility (options).
    #[serde(
        rename = "mIv",
        alias = "mlv",
        default,
        deserialize_with = "empty_string_as_none"
    )]
    pub mark_iv: Option<String>,
    /// Implied volatility of the trade (options).
    #[serde(rename = "iv", default, deserialize_with = "empty_string_as_none")]
    pub iv: Option<String>,
    /// Cross sequence.
    #[serde(default, deserialize_with = "option_number")]
    pub seq: Option<u64>,
}

crate::serde::internally_tagged! {
    tag = "type", remote = "KLineMsg";
    /// `from_json` parses this message through a plain struct (see `Frame`) so
    /// that errors keep the field path; the `Deserialize` impl is the fallback.
    #[derive(PartialEq, Debug)]
    pub enum KLineMsg {
        /// Current klines.
        #[serde(rename = "snapshot")]
        Snapshot {
            /// Topic of the message.
            topic: Topic,
            /// Time the system generated the data, milliseconds.
            ts: Timestamp,
            /// Message data.
            data: Vec<KLineSnapshotMsg>,
        },
    }
}

/// A kline (candle).
#[derive(PartialEq, Deserialize, Debug)]
pub struct KLineSnapshotMsg {
    /// Start time of the kline, milliseconds.
    pub start: Timestamp,
    /// End time of the kline, milliseconds.
    pub end: Timestamp,
    /// Kline interval.
    pub interval: Interval,
    /// Open price.
    pub open: Decimal,
    /// Close price (the last price while the kline is open).
    pub close: Decimal,
    /// Highest price.
    pub high: Decimal,
    /// Lowest price.
    pub low: Decimal,
    /// Volume: contracts for derivatives, base coin for spot.
    pub volume: Decimal,
    /// Turnover in the quote coin.
    pub turnover: Decimal,
    /// Whether the kline is closed.
    pub confirm: bool,
    /// Time of the last trade in the kline, milliseconds.
    pub timestamp: Timestamp,
}

crate::serde::internally_tagged! {
    tag = "type", remote = "OrderbookMsg";
    /// `from_json` parses this message through a plain struct (see `Frame`) so
    /// that errors keep the field path; the `Deserialize` impl is the fallback.
    #[derive(PartialEq, Debug)]
    pub enum OrderbookMsg {
        /// Full order book; replace the local book.
        #[serde(rename = "snapshot")]
        Snapshot {
            /// Message ID (option stream).
            #[serde(default, deserialize_with = "empty_string_as_none")]
            id: Option<String>,
            /// Topic of the message.
            topic: Topic,
            /// Time the system generated the data, milliseconds.
            ts: Timestamp,
            /// Message data.
            data: OrderbookDataMsg,
            /// Matching engine timestamp, milliseconds; correlates the order book with trades.
            cts: Timestamp,
        },
        /// Changed levels; size 0 removes a level.
        #[serde(rename = "delta")]
        Delta {
            /// Message ID (option stream).
            #[serde(default, deserialize_with = "empty_string_as_none")]
            id: Option<String>,
            /// Topic of the message.
            topic: Topic,
            /// Time the system generated the data, milliseconds.
            ts: Timestamp,
            /// Message data.
            data: OrderbookDataMsg,
            /// Matching engine timestamp, milliseconds; correlates the order book with trades.
            cts: Timestamp,
        },
    }
}

/// Order book levels of a snapshot or delta.
#[derive(PartialEq, Deserialize, Debug)]
pub struct OrderbookDataMsg {
    /// Symbol name
    #[serde(rename = "s")]
    pub symbol: String,
    /// Bid, buy side. For snapshot, sorted by price in descending order.
    /// For delta, size 0 means delete the price level
    #[serde(rename = "b")]
    pub bids: Vec<OrderbookLevel>,
    /// Ask, sell side. For snapshot, sorted by price in ascending order.
    /// For delta, size 0 means delete the price level
    #[serde(rename = "a")]
    pub asks: Vec<OrderbookLevel>,
    /// Update ID, is a sequence. Occasionally, you'll receive "u"=1, which is a snapshot
    /// data due to the restart of the websocket service. So please overwrite your local orderbook
    #[serde(rename = "u")]
    pub update_id: i64,
    /// Cross sequence. You can use this field to compare different levels orderbook data,
    /// and for the smaller seq, then it means the data is generated earlier
    pub seq: i64,
}

crate::serde::internally_tagged! {
    tag = "type", remote = "AllLiquidationMsg";
    /// `from_json` parses this message through a plain struct (see `Frame`) so
    /// that errors keep the field path; the `Deserialize` impl is the fallback.
    #[derive(PartialEq, Debug)]
    pub enum AllLiquidationMsg {
        /// Liquidations.
        #[serde(rename = "snapshot")]
        Snapshot {
            /// Topic of the message.
            topic: Topic,
            /// Time the system generated the data, milliseconds.
            ts: Timestamp,
            /// Message data.
            data: Vec<AllLiquidationSnapshotMsg>,
        },
    }
}

/// A liquidation.
#[derive(PartialEq, Deserialize, Debug)]
pub struct AllLiquidationSnapshotMsg {
    /// Update time, milliseconds.
    #[serde(rename = "T")]
    pub time: Timestamp,
    /// Symbol name.
    #[serde(rename = "s")]
    pub symbol: String,
    /// When you receive a Buy update, this means that a long position has been liquidated
    #[serde(rename = "S")]
    pub side: Side,
    /// Liquidated size.
    #[serde(rename = "v")]
    pub size: Decimal,
    /// Bankruptcy price.
    #[serde(rename = "p")]
    pub price: Decimal,
}

crate::serde::internally_tagged! {
    tag = "topic", remote = "TopicMessage";
    /// A private stream message. The topic may carry a category suffix
    /// (`order.linear`, `execution.fast.spot`, `dcp.future`); the variant
    /// names the topic and every data item carries its category.
    #[derive(PartialEq, Debug)]
    pub enum TopicMessage {
        /// Order updates (`order` topic).
        #[serde(rename = "order", alias = "order.spot", alias = "order.linear", alias = "order.inverse", alias = "order.option")]
        Order(PrivateMsg<Vec<OrderMsg>>),
        /// Position updates (`position` topic).
        #[serde(rename = "position", alias = "position.spot", alias = "position.linear", alias = "position.inverse", alias = "position.option")]
        Position(PrivateMsg<Vec<PositionMsg>>),
        /// Wallet updates (`wallet` topic).
        #[serde(rename = "wallet")]
        Wallet(PrivateMsg<Vec<WalletMsg>>),
        /// Executions (`execution` topic).
        #[serde(rename = "execution", alias = "execution.spot", alias = "execution.linear", alias = "execution.inverse", alias = "execution.option")]
        Execution(PrivateMsg<Vec<ExecutionMsg>>),
        /// Fast execution: fills arrive immediately, before settlement completes.
        #[serde(
            rename = "fastExecution",
            alias = "execution.fast",
            alias = "execution.fast.spot", alias = "execution.fast.linear", alias = "execution.fast.inverse", alias = "execution.fast.option"
        )]
        FastExecution(PrivateMsg<Vec<FastExecutionMsg>>),
        /// Option greek updates.
        #[serde(rename = "greeks")]
        Greeks(PrivateMsg<Vec<GreekMsg>>),
        /// Disconnection and Cancellation Protection status update.
        #[serde(rename = "dcp", alias = "dcp.future", alias = "dcp.spot", alias = "dcp.option")]
        Dcp(PrivateMsg<DcpMsg>),
    }
}

/// Envelope of a public stream message.
#[derive(PartialEq, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PublicMsg<T> {
    #[serde(default, deserialize_with = "empty_string_as_none")]
    id: Option<String>,
    #[serde(default, deserialize_with = "option_number")]
    cs: Option<u64>,
    ts: Timestamp,
    data: T,
}

/// Envelope of a private stream message.
#[derive(PartialEq, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PrivateMsg<T> {
    /// Message ID; empty for `execution.fast`, which has none.
    #[serde(default)]
    pub id: String,
    /// Data created timestamp (ms)
    pub creation_time: Timestamp,
    /// Updates.
    pub data: T,
}

/// An order update (`order` topic).
#[derive(PartialEq, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OrderMsg {
    /// Product type
    /// UTA2.0, UTA1.0: spot, linear, inverse, option
    /// Classic account: spot, linear, inverse.
    pub category: Category,
    /// Order ID
    pub order_id: String,
    /// User customized order ID
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub order_link_id: Option<String>,
    /// Whether to borrow.
    /// Unified spot only. 0: false, 1: true.
    /// Classic spot is not supported, always 0
    #[serde(default, deserialize_with = "string_to_option_bool")]
    pub is_leverage: Option<bool>,
    /// Block trade ID
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub block_trade_id: Option<String>,
    /// Symbol name
    pub symbol: String,
    /// Order price
    pub price: Decimal,
    /// Dedicated field for EU liquidity provider
    #[serde(default, deserialize_with = "option_decimal")]
    pub broker_order_price: Option<Decimal>,
    /// Order qty
    pub qty: Decimal,
    /// Side. Buy,Sell
    pub side: Side,
    /// Position index. Used to identify positions in different position modes.
    pub position_idx: PositionIdx,
    /// Order status
    pub order_status: OrderStatus,
    /// Order create type
    /// Only for category=linear or inverse
    /// Spot, Option do not have this key
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub create_type: Option<CreateType>,
    /// Cancel type
    pub cancel_type: CancelType,
    /// Reject reason. Classic spot is not supported
    pub reject_reason: RejectReason,
    /// Average filled price
    /// returns "" for those orders without avg price, and also for those classic account orders have partilly filled but cancelled at the end
    /// Classic Spot: not supported, always ""
    #[serde(default, deserialize_with = "option_decimal")]
    pub avg_price: Option<Decimal>,
    /// The remaining qty not executed. Classic spot is not supported
    #[serde(default, deserialize_with = "option_decimal")]
    pub leaves_qty: Option<Decimal>,
    /// The estimated value not executed. Classic spot is not supported
    #[serde(default, deserialize_with = "option_decimal")]
    pub leaves_value: Option<Decimal>,
    /// Cumulative executed order qty
    pub cum_exec_qty: Decimal,
    /// Cumulative executed order value.
    pub cum_exec_value: Decimal,
    /// Cumulative executed trading fee.
    /// Classic spot: it is the latest execution fee for order.
    /// After upgraded to the Unified account, you can use execFee for each fill in Execution topic
    pub cum_exec_fee: Decimal,
    /// linear, spot: Cumulative trading fee details instead of cumExecFee
    pub cum_fee_detail: Option<serde_json::Value>,
    /// Closed profit and loss for each close position order. The figure is the same as "closedPnl" from Get Closed PnL
    pub closed_pnl: Decimal,
    /// Trading fee currency for Spot only. Please understand Spot trading fee currency here
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub fee_currency: Option<String>,
    /// Time in force
    pub time_in_force: TimeInForce,
    /// Order type. Market,Limit. For TP/SL order, it means the order type after triggered
    pub order_type: OrderType,
    /// Stop order type
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub stop_order_type: Option<StopOrderType>,
    /// The trigger type of Spot OCO order.OcoTriggerByUnknown, OcoTriggerByTp, OcoTriggerByBySl. Classic spot is not supported
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub oco_trigger_by: Option<OcoTriggerBy>,
    /// Implied volatility
    #[serde(deserialize_with = "option_decimal")]
    pub order_iv: Option<Decimal>,
    /// The unit for qty when create Spot market orders for UTA account. baseCoin, quoteCoin
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub market_unit: Option<String>,
    /// Spot and Futures market order slippage tolerance type TickSize, Percent, UNKNOWN(default)
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub slippage_tolerance_type: Option<SlippageToleranceType>,
    /// Slippage tolerance value
    #[serde(default, deserialize_with = "option_decimal")]
    pub slippage_tolerance: Option<Decimal>,
    /// Trigger price. If stopOrderType=TrailingStop, it is activate price. Otherwise, it is trigger price
    #[serde(deserialize_with = "option_decimal")]
    pub trigger_price: Option<Decimal>,
    /// Take profit price
    #[serde(deserialize_with = "option_decimal")]
    pub take_profit: Option<Decimal>,
    /// Stop loss price
    #[serde(deserialize_with = "option_decimal")]
    pub stop_loss: Option<Decimal>,
    /// TP/SL mode, Full: entire position for TP/SL. Partial: partial position tp/sl. Spot does not have this field, and Option returns always ""
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub tpsl_mode: Option<TpslMode>,
    /// The limit order price when take profit price is triggered
    #[serde(deserialize_with = "option_decimal")]
    pub tp_limit_price: Option<Decimal>,
    /// The limit order price when stop loss price is triggered
    #[serde(deserialize_with = "option_decimal")]
    pub sl_limit_price: Option<Decimal>,
    /// The price type to trigger take profit
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub tp_trigger_by: Option<TriggerBy>,
    /// The price type to trigger stop loss
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub sl_trigger_by: Option<TriggerBy>,
    /// Trigger direction. 1: rise, 2: fall
    pub trigger_direction: TriggerDirection,
    /// The price type of trigger price
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub trigger_by: Option<TriggerBy>,
    /// Last price when place the order, Spot is not applicable
    #[serde(deserialize_with = "option_decimal")]
    pub last_price_on_created: Option<Decimal>,
    /// Reduce only. true means reduce position size
    pub reduce_only: bool,
    /// Close on trigger.
    pub close_on_trigger: bool,
    /// Place type, option used. iv, price
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub place_type: Option<PlaceType>,
    /// SMP execution type
    pub smp_type: SmpType,
    /// Smp group ID. If the UID has no group, it is 0 by default
    #[serde(deserialize_with = "number")]
    pub smp_group: i64,
    /// The counterparty's orderID which triggers this SMP execution
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub smp_order_id: Option<String>,
    /// Order created timestamp (ms)
    #[serde(deserialize_with = "number")]
    pub created_time: Timestamp,
    /// Order updated timestamp (ms)
    #[serde(deserialize_with = "number")]
    pub updated_time: Timestamp,
    /// Whether the order matched an RPI order as the counterparty.
    #[serde(default)]
    pub rpi_taker_access: Option<bool>,
    /// Cumulative quantity matched against RPI orders as the counterparty.
    #[serde(default, deserialize_with = "option_decimal")]
    pub rpi_matched_qty: Option<Decimal>,
    /// The parent order of an attached take-profit or stop-loss order
    /// (futures and options).
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub parent_order_link_id: Option<String>,
}

/// A position update (`position` topic).
#[derive(PartialEq, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PositionMsg {
    /// Product type
    pub category: Category,
    /// Symbol name
    pub symbol: String,
    /// Position side. Buy: long, Sell: short
    /// one-way mode: classic & UTA1.0(inverse), an empty position returns None.
    /// UTA2.0(linear, inverse) & UTA1.0(linear): either one-way or hedge mode returns an empty string "" for an empty position.
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub side: Option<Side>,
    /// Position size
    pub size: Decimal,
    /// Used to identify positions in different position modes
    pub position_idx: PositionIdx,
    /// Position value
    pub position_value: Decimal,
    /// Risk tier ID
    /// for portfolio margin mode, this field returns 0, which means risk limit rules are invalid
    #[serde(deserialize_with = "number")]
    pub risk_id: i64,
    /// Risk limit value
    /// for portfolio margin mode, this field returns 0, which means risk limit rules are invalid
    #[serde(default, deserialize_with = "option_decimal")]
    pub risk_limit_value: Option<Decimal>,
    /// Entry price
    pub entry_price: Decimal,
    /// Mark price
    pub mark_price: Decimal,
    /// Position leverage
    /// for portfolio margin mode, this field returns "", which means leverage rules are invalid
    pub leverage: Decimal,
    /// Whether to add margin automatically. 0: false, 1: true. For UTA, it is meaningful only when UTA enables ISOLATED_MARGIN
    #[serde(default, deserialize_with = "int_to_bool")]
    pub auto_add_margin: bool,
    /// Initial margin, the same value as positionIMByMp, please note this change The New Margin Calculation: Adjustments and Implications
    /// Portfolio margin mode: returns ""
    #[serde(rename = "positionIM", default, deserialize_with = "option_decimal")]
    pub position_im: Option<Decimal>,
    /// Maintenance margin, the same value as positionMMByMp
    /// Portfolio margin mode: returns ""
    #[serde(rename = "positionMM", default, deserialize_with = "option_decimal")]
    pub position_mm: Option<Decimal>,
    /// Initial margin calculated by mark price, the same value as positionIM
    /// Portfolio margin mode: returns ""
    #[serde(
        rename = "positionIMByMp",
        default,
        deserialize_with = "option_decimal"
    )]
    pub position_im_by_mp: Option<Decimal>,
    /// Maintenance margin calculated by mark price, the same value as positionMM
    /// Portfolio margin mode: returns ""
    #[serde(
        rename = "positionMMByMp",
        default,
        deserialize_with = "option_decimal"
    )]
    pub position_mm_by_mp: Option<Decimal>,
    /// Position liquidation price
    /// Isolated margin:
    /// it is the real price for isolated and cross positions, and keeps "" when liqPrice <= minPrice or liqPrice >= maxPrice
    /// Cross margin:
    /// it is an estimated price for cross positions(because the unified mode controls the risk rate according to the account), and keeps "" when liqPrice <= minPrice or liqPrice >= maxPrice
    /// this field is empty for Portfolio Margin Mode, and no liquidation price will be provided
    #[serde(default, deserialize_with = "option_decimal")]
    pub liq_price: Option<Decimal>,
    /// Take profit price
    pub take_profit: Decimal,
    /// Stop loss price
    pub stop_loss: Decimal,
    /// Trailing stop
    pub trailing_stop: Decimal,
    /// Unrealised profit and loss
    pub unrealised_pnl: Decimal,
    /// The realised PnL for the current holding position
    pub cur_realised_pnl: Decimal,
    /// USDC contract session avg price, it is the same figure as avg entry price shown in the web UI
    #[serde(default, deserialize_with = "option_decimal")]
    pub session_avg_price: Option<Decimal>,
    /// Break even price (linear and inverse only).
    #[serde(default, deserialize_with = "option_decimal")]
    pub break_even_price: Option<Decimal>,
    /// Net delta ratio; option delta is excluded from the calculation.
    #[serde(default, deserialize_with = "option_decimal")]
    pub net_delta_ratio: Option<Decimal>,
    /// Position open timestamp (ms); `None` when not provided.
    #[serde(default, deserialize_with = "option_number")]
    pub open_time: Option<Timestamp>,
    /// Delta
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub delta: Option<String>,
    /// Gamma
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub gamma: Option<String>,
    /// Vega
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub vega: Option<String>,
    /// Theta
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub theta: Option<String>,
    /// Cumulative realised pnl
    /// Futures & Perp: it is the all time cumulative realised P&L
    /// Option: it is the realised P&L when you hold that position
    pub cum_realised_pnl: Decimal,
    /// Position status. Normal, Liq, Adl
    pub position_status: PositionStatus,
    /// Auto-deleverage rank indicator. What is Auto-Deleveraging?
    pub adl_rank_indicator: AdlRankIndicator,
    /// Useful when Bybit lower the risk limit
    /// true: Only allowed to reduce the position. You can consider a series of measures, e.g., lower the risk limit, decrease leverage or reduce the position, add margin, or cancel orders, after these operations, you can call confirm new risk limit endpoint to check if your position can be removed the reduceOnly mark
    /// false: There is no restriction, and it means your position is under the risk when the risk limit is systematically adjusted
    /// Only meaningful for isolated margin & cross margin of USDT Perp, USDC Perp, USDC Futures, Inverse Perp and Inverse Futures, meaningless for others
    pub is_reduce_only: bool,
    /// Useful when Bybit lower the risk limit
    /// When isReduceOnly=true: the timestamp (ms) when the MMR will be forcibly adjusted by the system
    /// When isReduceOnly=false: the timestamp when the MMR had been adjusted by system
    /// It returns the timestamp when the system operates, and if you manually operate, there is no timestamp
    /// Keeps "" by default, if there was a lower risk limit system adjustment previously, it shows that system operation timestamp
    /// Only meaningful for isolated margin & cross margin of USDT Perp, USDC Perp, USDC Futures, Inverse Perp and Inverse Futures, meaningless for others
    #[serde(deserialize_with = "option_number")]
    pub mmr_sys_updated_time: Option<Timestamp>,
    /// Useful when Bybit lower the risk limit
    /// When isReduceOnly=true: the timestamp (ms) when the leverage will be forcibly adjusted by the system
    /// When isReduceOnly=false: the timestamp when the leverage had been adjusted by system
    /// It returns the timestamp when the system operates, and if you manually operate, there is no timestamp
    /// Keeps "" by default, if there was a lower risk limit system adjustment previously, it shows that system operation timestamp
    /// Only meaningful for isolated margin & cross margin of USDT Perp, USDC Perp, USDC Futures, Inverse Perp and Inverse Futures, meaningless for others
    #[serde(deserialize_with = "option_number")]
    pub leverage_sys_updated_time: Option<Timestamp>,
    /// Timestamp of the first time a position was created on this symbol (ms)
    #[serde(deserialize_with = "number")]
    pub created_time: Timestamp,
    /// Position data updated timestamp (ms)
    #[serde(deserialize_with = "number")]
    pub updated_time: Timestamp,
    /// Cross sequence, used to associate each fill and each position update
    /// Different symbols may have the same seq, please use seq + symbol to check unique
    /// Returns "-1" if the symbol has never been traded
    /// Returns the seq updated by the last transaction when there are setting like leverage, risk limit
    pub seq: i64,
}

/// Wallet balance of an account type (`wallet` topic).
#[derive(PartialEq, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct WalletMsg {
    /// Account type.
    /// UTA2.0: UNIFIED
    /// UTA1.0: UNIFIED (spot/linear/options), CONTRACT(inverse)
    /// Classic: CONTRACT, SPOT
    pub account_type: AccountType,
    /// Account IM rate
    /// You can refer to this Glossary to understand the below fields calculation and mearning
    /// All below account wide fields are not applicable to
    /// UTA2.0(isolated margin),
    /// UTA1.0(isolated margin), UTA1.0(CONTRACT),
    /// classic account(SPOT, CONTRACT)
    #[serde(rename = "accountIMRate")]
    pub account_im_rate: Decimal,
    /// Account MM rate
    #[serde(rename = "accountMMRate")]
    pub account_mm_rate: Decimal,
    /// Account total equity (USD)
    pub total_equity: Decimal,
    /// Account wallet balance (USD): ∑Asset Wallet Balance By USD value of each asset
    pub total_wallet_balance: Decimal,
    /// Account margin balance (USD): totalWalletBalance + totalPerpUPL
    pub total_margin_balance: Decimal,
    /// Account available balance (USD), Cross Margin: totalMarginBalance - totalInitialMargin
    pub total_available_balance: Decimal,
    /// Account Perps and Futures unrealised p&l (USD): ∑Each Perp and USDC Futures upl by base coin
    #[serde(rename = "totalPerpUPL")]
    pub total_perp_upl: Decimal,
    /// Account initial margin (USD): ∑Asset Total Initial Margin Base Coin
    pub total_initial_margin: Decimal,
    /// Account maintenance margin (USD): ∑ Asset Total Maintenance Margin Base Coin
    pub total_maintenance_margin: Decimal,
    /// You can ignore this field, and refer to accountIMRate, which has the same calculation
    #[serde(rename = "accountIMRateByMp")]
    pub account_im_rate_by_mp: Decimal,
    /// You can ignore this field, and refer to accountMMRate, which has the same calculation
    #[serde(rename = "accountMMRateByMp")]
    pub account_mm_rate_by_mp: Decimal,
    /// You can ignore this field, and refer to totalInitialMargin, which has the same calculation
    #[serde(rename = "totalInitialMarginByMp")]
    pub total_initial_margin_by_mp: Decimal,
    /// You can ignore this field, and refer to totalMaintenanceMargin, which has the same calculation
    #[serde(rename = "totalMaintenanceMarginByMp")]
    pub total_maintenance_margin_by_mp: Decimal,
    /// Balances by coin.
    #[serde(deserialize_with = "hash_map")]
    pub coin: HashMap<String, WalletCoin>,
}

/// An execution (`execution` topic).
#[derive(PartialEq, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionMsg {
    /// Product type spot, linear, inverse, option
    pub category: Category,
    /// Symbol name
    pub symbol: String,
    /// The unit for qty of a Spot market order: `baseCoin`, `quoteCoin`.
    /// Sent in the stream example of the docs but not in the field list.
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub market_unit: Option<String>,
    /// Whether to borrow. 0: false, 1: true
    #[serde(default, deserialize_with = "string_to_bool")]
    pub is_leverage: bool,
    /// Order ID
    pub order_id: String,
    /// User customized order ID
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub order_link_id: Option<String>,
    /// Side. Buy,Sell
    pub side: Side,
    /// Order price
    pub order_price: Decimal,
    /// Order qty
    pub order_qty: Decimal,
    /// The remaining qty not executed
    pub leaves_qty: Decimal,
    /// Order create type
    /// Spot, Option do not have this key
    pub create_type: CreateType,
    /// Order type. Market,Limit
    pub order_type: OrderType,
    /// Stop order type. If the order is not stop order, any type is not returned
    pub stop_order_type: StopOrderType,
    /// Executed trading fee. You can get spot fee currency instruction here
    pub exec_fee: Decimal,
    /// Execution ID
    pub exec_id: String,
    /// Execution price
    pub exec_price: Decimal,
    /// Execution qty
    pub exec_qty: Decimal,
    /// Profit and Loss for each close position execution. The value keeps consistent with the field "cashFlow" in the Get Transaction Log
    pub exec_pnl: Decimal,
    /// Executed type
    pub exec_type: ExecType,
    /// Executed order value
    pub exec_value: Decimal,
    /// Executed timestamp (ms)
    #[serde(deserialize_with = "number")]
    pub exec_time: Timestamp,
    /// Is maker order. true: maker, false: taker
    pub is_maker: bool,
    /// Trading fee rate
    pub fee_rate: Decimal,
    /// Implied volatility. valid for option
    #[serde(default, deserialize_with = "option_decimal")]
    pub trade_iv: Option<Decimal>,
    /// Implied volatility of mark price. valid for option
    #[serde(default, deserialize_with = "option_decimal")]
    pub mark_iv: Option<Decimal>,
    /// The mark price of the symbol when executing. valid for option
    pub mark_price: Decimal,
    /// The index price of the symbol when executing. valid for option
    #[serde(default, deserialize_with = "option_decimal")]
    pub index_price: Option<Decimal>,
    /// The underlying price of the symbol when executing. valid for option
    #[serde(default, deserialize_with = "option_decimal")]
    pub underlying_price: Option<Decimal>,
    /// Paradigm block trade ID
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub block_trade_id: Option<String>,
    /// Closed position size
    pub closed_size: Decimal,
    /// Extra trading fee information. Currently, this data is returned only for kyc=Indian user or spot orders placed on the Indonesian site or spot fiat currency orders placed on the EU site. In other cases, an empty string is returned. Enum: feeType, subFeeType
    #[serde(default, deserialize_with = "empty_string_or_vec")]
    pub extra_fees: Option<Vec<ExtraFee>>,
    /// Cross sequence, used to associate each fill and each position update
    /// The seq will be the same when conclude multiple transactions at the same time
    /// Different symbols may have the same seq, please use seq + symbol to check unique
    pub seq: i64,
    /// Trading fee currency
    pub fee_currency: String,
}

/// Extra fee of an execution (regional sites only).
#[derive(PartialEq, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExtraFee {
    /// Coin of the fee.
    pub fee_coin: String,
    /// Fee type.
    pub fee_type: ExtraFeeType,
    /// Fee subtype.
    pub sub_fee_type: ExtraSubFeeType,
    /// Fee rate.
    pub fee_rate: Decimal,
    /// Fee amount.
    pub fee: Decimal,
}

/// A fill from the `fastExecution` private WS topic.
///
/// This is a condensed view of an execution that arrives immediately when an
/// order is matched, before the normal settlement cycle that drives
/// [`ExecutionMsg`]. The field set is smaller than [`ExecutionMsg`].
#[derive(PartialEq, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FastExecutionMsg {
    /// Product type.
    pub category: Category,
    /// Symbol name.
    pub symbol: String,
    /// Execution ID.
    pub exec_id: String,
    /// Execution price.
    pub exec_price: Decimal,
    /// Execution qty.
    pub exec_qty: Decimal,
    /// Order ID.
    pub order_id: String,
    /// Whether the fill was a maker.
    pub is_maker: bool,
    /// User customized order ID; always empty for a maker fill.
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub order_link_id: Option<String>,
    /// Side.
    pub side: Side,
    /// Executed timestamp (ms).
    #[serde(deserialize_with = "number")]
    pub exec_time: Timestamp,
    /// Cross sequence, shared with the position update of the same fill.
    pub seq: i64,
}

/// A data point from the `greeks` private WS topic.
///
/// Sent once per second when there is an option position. Contains the
/// aggregate net greeks across all option positions for the base coin.
#[derive(PartialEq, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct GreekMsg {
    /// Base coin.
    pub base_coin: String,
    /// Delta of all option positions of the base coin.
    pub total_delta: Decimal,
    /// Gamma of all option positions of the base coin.
    pub total_gamma: Decimal,
    /// Vega of all option positions of the base coin.
    pub total_vega: Decimal,
    /// Theta of all option positions of the base coin.
    pub total_theta: Decimal,
}

/// Data from the `dcp` private WS topic (Disconnection and Cancellation
/// Protection status update).
#[derive(PartialEq, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DcpMsg {
    /// Product class affected: e.g. `"OPTIONS"`, `"DERIVATIVES"`.
    pub product: String,
    /// Current DCP status. `"ON"` or `"OFF"`.
    pub dcp_status: String,
    /// The time window (seconds) configured for DCP.
    pub time_window: u64,
    /// Timestamp of the last status change (ms).
    #[serde(deserialize_with = "number")]
    pub updated_at: Timestamp,
}

#[cfg(test)]
mod tests {
    use rust_decimal::dec;

    use crate::DepthLevel;
    use crate::serde::{Unique, deserialize_json, strict};

    /// Parse with both the fast path and the untagged impl, check that they
    /// agree and that neither ignored a field.
    fn parse(json: &str) -> IncomingMessage {
        let fast = strict(|| IncomingMessage::from_json(json).unwrap());
        let untagged: IncomingMessage = strict(|| deserialize_json(json).unwrap());
        assert_eq!(fast, untagged);
        fast
    }

    use super::*;

    #[test]
    fn deserialize_incoming_message_command_subscribe() {
        let json = r#"{"success":true,"ret_msg":"","conn_id":"c0c928a4-daab-460d-b186-45e90a10a3d4","req_id":"","op":"subscribe"}"#;
        let expected = IncomingMessage::Command(CommandMsg::Subscribe {
            req_id: None,
            ret_msg: None,
            conn_id: String::from("c0c928a4-daab-460d-b186-45e90a10a3d4"),
            success: true,
        });

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_command_unsubscribe() {
        let json = r#"{"success":true,"ret_msg":"","conn_id":"c0c928a4-daab-460d-b186-45e90a10a3d4","req_id":"","op":"unsubscribe"}"#;
        let expected = IncomingMessage::Command(CommandMsg::Unsubscribe {
            req_id: None,
            ret_msg: None,
            conn_id: String::from("c0c928a4-daab-460d-b186-45e90a10a3d4"),
            success: true,
        });

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_ticker_delta() {
        let json = r#"{
		    "topic": "tickers.BTCUSDT",
		    "type": "delta",
		    "data": {
		        "symbol": "BTCUSDT",
		        "tickDirection": "PlusTick",
		        "price24hPcnt": "-0.015895",
		        "lastPrice": "63948.50",
		        "turnover24h": "6793884423.5518",
		        "volume24h": "105991.3760",
		        "bid1Price": "63948.40",
		        "bid1Size": "3.439",
		        "ask1Price": "63948.50",
		        "ask1Size": "2.566"
		    },
		    "cs": 195377749067,
		    "ts": 1718995014034
		}"#;
        let ticker_delta = TickerMsg::Delta {
            topic: Topic::Ticker(String::from("BTCUSDT")),
            cs: Some(195377749067),
            ts: 1718995014034,
            data: TickerDeltaMsg {
                basis: None,
                single_open_interest: None,
                single_open_interest_value: None,
                funding_interval_hour: None,
                funding_cap: None,
                basis_rate_year: None,
                symbol: String::from("BTCUSDT"),
                tick_direction: Some(TickDirection::PlusTick),
                last_price: Some(dec!(63948.5)),
                pre_open_price: None,
                pre_qty: None,
                cur_pre_listing_phase: None,
                prev_price24h: None,
                price24h_pcnt: Some(dec!(-0.015895)),
                high_price24h: None,
                low_price24h: None,
                prev_price1h: None,
                mark_price: None,
                index_price: None,
                open_interest: None,
                open_interest_value: None,
                turnover24h: Some(dec!(6793884423.5518)),
                volume24h: Some(dec!(105991.376)),
                funding_rate: None,
                next_funding_time: None,
                bid1_price: Some(dec!(63948.4)),
                bid1_size: Some(dec!(3.439)),
                ask1_price: Some(dec!(63948.5)),
                ask1_size: Some(dec!(2.566)),
                delivery_time: None,
                basis_rate: None,
                delivery_fee_rate: None,
                predicted_delivery_price: None,
            },
        };
        let expected = IncomingMessage::Ticker(Box::new(ticker_delta));

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_ticker_snapshot() {
        // Category: linear.
        let json = r#"{
		    "topic": "tickers.BTCUSDT",
		    "type": "snapshot",
		    "data": {
                "symbol":"BTCUSDT",
                "tickDirection":"ZeroPlusTick",
                "price24hPcnt":"-0.044555",
                "lastPrice":"84594.40",
                "prevPrice24h":"88539.30",
                "highPrice24h":"89389.90",
                "lowPrice24h":"82055.60",
                "prevPrice1h":"84307.20",
                "markPrice":"84594.00",
                "indexPrice":"84650.47",
                "openInterest":"52903.75",
                "openInterestValue":"4475339827.50",
                "turnover24h":"17166562011.6514",
                "volume24h":"200176.9910",
                "nextFundingTime":"1740643200000",
                "fundingRate":"-0.00016974",
                "bid1Price":"84594.30",
                "bid1Size":"6.777",
                "ask1Price":"84594.40",
                "ask1Size":"0.660",
                "preOpenPrice":"",
                "preQty":"",
                "curPreListingPhase":""
		    },
		    "cs": 337149693308,
		    "ts": 1740622194359
		}"#;
        let ticker_snapshot = TickerMsg::Snapshot {
            id: None,
            topic: Topic::Ticker(String::from("BTCUSDT")),
            cs: Some(337149693308),
            ts: 1740622194359,
            data: TickerSnapshot::Linear(TickerSnapshotMsg {
                basis: None,
                single_open_interest: None,
                single_open_interest_value: None,
                funding_interval_hour: None,
                funding_cap: None,
                basis_rate_year: None,
                symbol: String::from("BTCUSDT"),
                tick_direction: TickDirection::ZeroPlusTick,
                last_price: dec!(84594.40),
                pre_open_price: None,
                pre_qty: None,
                cur_pre_listing_phase: None,
                prev_price24h: dec!(88539.30),
                price24h_pcnt: dec!(-0.044555),
                high_price24h: dec!(89389.90),
                low_price24h: dec!(82055.60),
                prev_price1h: dec!(84307.20),
                mark_price: dec!(84594.00),
                index_price: dec!(84650.47),
                open_interest: dec!(52903.75),
                open_interest_value: dec!(4475339827.50),
                turnover24h: dec!(17166562011.6514),
                volume24h: dec!(200176.9910),
                funding_rate: Some(dec!(-0.00016974)),
                next_funding_time: 1740643200000,
                bid1_price: dec!(84594.30),
                bid1_size: dec!(6.777),
                ask1_price: dec!(84594.40),
                ask1_size: dec!(0.660),
                delivery_time: None,
                basis_rate: None,
                delivery_fee_rate: None,
                predicted_delivery_price: None,
            }),
        };
        let expected = IncomingMessage::Ticker(Box::new(ticker_snapshot));

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_trade_snapshot() {
        // Category: linear.
        let json = r#"{
            "topic":"publicTrade.BTCUSDT",
            "type":"snapshot",
            "ts":1741433245359,
            "data":[
                {
                    "T":1741433245357,
                    "s":"BTCUSDT",
                    "S":"Buy",
                    "v":"0.007",
                    "p":"85821.00",
                    "L":"PlusTick",
                    "i":"485eaa70-df6e-5260-bbef-4f7324e3c5d9",
                    "BT":false
                }
            ]
        }"#;
        let expected = IncomingMessage::Trade(TradeMsg::Snapshot {
            id: None,
            topic: Topic::Trade(String::from("BTCUSDT")),
            ts: 1741433245359,
            data: vec![TradeSnapshotMsg {
                seq: None,
                time: 1741433245357,
                symbol: String::from("BTCUSDT"),
                side: Side::Buy,
                size: dec!(0.007),
                price: dec!(85821.00),
                tick_direction: Some(TickDirection::PlusTick),
                trade_id: String::from("485eaa70-df6e-5260-bbef-4f7324e3c5d9"),
                block_trade: false,
                rpi_trade: None,
                mark_price: None,
                index_price: None,
                mark_iv: None,
                iv: None,
            }],
        });

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_orderbook_snapshot() {
        // Category: linear.
        let json = r#"{
            "topic":"orderbook.50.BTCUSDT",
            "type":"snapshot",
            "ts":1672304484978,
            "data":{
                "s":"BTCUSDT",
                "b":[
                    ["16493.50","0.006"],
                    ["16493.00","0.100"]
                ],
                "a":[
                    ["16611.00","0.029"],
                    ["16612.00","0.213"]
                ],
                "u":18521288,
                "seq":7961638724
            },
            "cts":1672304484976
        }"#;
        let expected = IncomingMessage::Orderbook(OrderbookMsg::Snapshot {
            id: None,
            topic: Topic::Orderbook {
                symbol: String::from("BTCUSDT"),
                depth: DepthLevel::Level50,
            },
            ts: 1672304484978,
            data: OrderbookDataMsg {
                symbol: String::from("BTCUSDT"),
                bids: vec![
                    OrderbookLevel {
                        price: dec!(16493.50),
                        size: dec!(0.006),
                    },
                    OrderbookLevel {
                        price: dec!(16493.00),
                        size: dec!(0.100),
                    },
                ],
                asks: vec![
                    OrderbookLevel {
                        price: dec!(16611.00),
                        size: dec!(0.029),
                    },
                    OrderbookLevel {
                        price: dec!(16612.00),
                        size: dec!(0.213),
                    },
                ],
                update_id: 18521288,
                seq: 7961638724,
            },
            cts: 1672304484976,
        });

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_orderbook_delta() {
        // Category: linear.
        let json = r#"{
            "topic":"orderbook.50.BTCUSDT",
            "type":"delta",
            "ts":1687940967466,
            "data":{
                "s":"BTCUSDT",
                "b":[
                    ["30247.20","30.028"],
                    ["30245.40","0.224"],
                    ["30242.10","0.000"]
                ],
                "a":[
                    ["30248.67","0.033"],
                    ["30249.20","0.000"]
                ],
                "u":177400507,
                "seq":66544703342
            },
            "cts":1687940967464
        }"#;
        let expected = IncomingMessage::Orderbook(OrderbookMsg::Delta {
            id: None,
            topic: Topic::Orderbook {
                symbol: String::from("BTCUSDT"),
                depth: DepthLevel::Level50,
            },
            ts: 1687940967466,
            data: OrderbookDataMsg {
                symbol: String::from("BTCUSDT"),
                bids: vec![
                    OrderbookLevel {
                        price: dec!(30247.20),
                        size: dec!(30.028),
                    },
                    OrderbookLevel {
                        price: dec!(30245.40),
                        size: dec!(0.224),
                    },
                    OrderbookLevel {
                        price: dec!(30242.10),
                        size: dec!(0.000),
                    },
                ],
                asks: vec![
                    OrderbookLevel {
                        price: dec!(30248.67),
                        size: dec!(0.033),
                    },
                    OrderbookLevel {
                        price: dec!(30249.20),
                        size: dec!(0.000),
                    },
                ],
                update_id: 177400507,
                seq: 66544703342,
            },
            cts: 1687940967464,
        });

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_all_liquidation_snapshot() {
        // Category: linear.
        let json = r#"{
            "topic":"allLiquidation.BTCUSDT",
            "type":"snapshot",
            "ts":1741450605553,
            "data":[
                {
                    "T":1741450605236,
                    "s":"BTCUSDT",
                    "S":"Buy",
                    "v":"0.001",
                    "p":"85823.60"
                }
            ]
        }"#;
        let expected = AllLiquidationMsg::Snapshot {
            topic: Topic::AllLiquidation(String::from("BTCUSDT")),
            ts: 1741450605553,
            data: vec![AllLiquidationSnapshotMsg {
                time: 1741450605236,
                symbol: String::from("BTCUSDT"),
                side: Side::Buy,
                size: dec!(0.001),
                price: dec!(85823.60),
            }],
        };

        let message = parse(json);

        assert_eq!(IncomingMessage::AllLiquidation(expected), message);
    }

    #[test]
    fn deserialize_incoming_message_order() {
        let json = r#"{
            "id": "5923240c6880ab-c59f-420b-9adb-3639adc9dd90",
            "topic": "order",
            "creationTime": 1672364262474,
            "data": [
                {
                    "symbol": "ETH-30DEC22-1400-C",
                    "orderId": "5cf98598-39a7-459e-97bf-76ca765ee020",
                    "side": "Sell",
                    "orderType": "Market",
                    "cancelType": "UNKNOWN",
                    "price": "72.5",
                    "qty": "1",
                    "orderIv": "",
                    "timeInForce": "IOC",
                    "orderStatus": "Filled",
                    "orderLinkId": "",
                    "lastPriceOnCreated": "",
                    "reduceOnly": false,
                    "leavesQty": "",
                    "leavesValue": "",
                    "cumExecQty": "1",
                    "cumExecValue": "75",
                    "avgPrice": "75",
                    "blockTradeId": "",
                    "positionIdx": 0,
                    "cumExecFee": "0.358635",
                    "closedPnl": "0",
                    "createdTime": "1672364262444",
                    "updatedTime": "1672364262457",
                    "rejectReason": "EC_NoError",
                    "stopOrderType": "",
                    "tpslMode": "",
                    "triggerPrice": "",
                    "takeProfit": "",
                    "stopLoss": "",
                    "tpTriggerBy": "",
                    "slTriggerBy": "",
                    "tpLimitPrice": "",
                    "slLimitPrice": "",
                    "triggerDirection": 0,
                    "triggerBy": "",
                    "closeOnTrigger": false,
                    "category": "option",
                    "placeType": "price",
                    "smpType": "None",
                    "smpGroup": 0,
                    "smpOrderId": "",
                    "feeCurrency": "",
                    "cumFeeDetail": {
                        "MNT": "0.00242968"
                    }
                }
            ]
        }"#;
        let order = PrivateMsg {
            id: String::from("5923240c6880ab-c59f-420b-9adb-3639adc9dd90"),
            creation_time: 1672364262474,
            data: vec![OrderMsg {
                parent_order_link_id: None,
                rpi_taker_access: None,
                rpi_matched_qty: None,
                category: Category::Option,
                order_id: String::from("5cf98598-39a7-459e-97bf-76ca765ee020"),
                order_link_id: None,
                is_leverage: None,
                block_trade_id: None,
                symbol: String::from("ETH-30DEC22-1400-C"),
                price: dec!(72.5),
                broker_order_price: None,
                qty: dec!(1.0),
                side: Side::Sell,
                position_idx: PositionIdx::OneWay,
                order_status: OrderStatus::Filled,
                create_type: None,
                cancel_type: CancelType::UNKNOWN,
                reject_reason: RejectReason::EcNoError,
                avg_price: Some(dec!(75.0)),
                leaves_qty: None,
                leaves_value: None,
                cum_exec_qty: dec!(1.0),
                cum_exec_value: dec!(75.0),
                cum_exec_fee: dec!(0.358635),
                closed_pnl: dec!(0.0),
                fee_currency: None,
                time_in_force: TimeInForce::IOC,
                order_type: OrderType::Market,
                stop_order_type: None,
                oco_trigger_by: None,
                order_iv: None,
                market_unit: None,
                slippage_tolerance_type: None,
                slippage_tolerance: None,
                trigger_price: None,
                take_profit: None,
                stop_loss: None,
                tpsl_mode: None,
                tp_limit_price: None,
                sl_limit_price: None,
                tp_trigger_by: None,
                sl_trigger_by: None,
                trigger_direction: TriggerDirection::UNKNOWN,
                trigger_by: None,
                last_price_on_created: None,
                reduce_only: false,
                close_on_trigger: false,
                place_type: Some(PlaceType::Price),
                smp_type: SmpType::None,
                smp_group: 0,
                smp_order_id: None,
                created_time: 1672364262444,
                updated_time: 1672364262457,
                cum_fee_detail: Some(serde_json::from_str(r#"{"MNT": "0.00242968"}"#).unwrap()),
            }],
        };
        let expected = IncomingMessage::Topic(TopicMessage::Order(order));

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_order2() {
        let json = r#"{"topic":"order","id":"108985347_ADAUSDT_140667095077548","creationTime":1766436947942,"data":[{"category":"linear","symbol":"ADAUSDT","orderId":"ae802ad5-af70-4957-ba72-86ad7fc9c24d","orderLinkId":"","blockTradeId":"","side":"Buy","positionIdx":0,"orderStatus":"Filled","cancelType":"UNKNOWN","rejectReason":"EC_NoError","timeInForce":"IOC","isLeverage":"","price":"0.3862","qty":"15","avgPrice":"0.3679","leavesQty":"0","leavesValue":"0","cumExecQty":"15","cumExecValue":"5.5185","cumExecFee":"0.00303518","orderType":"Market","stopOrderType":"","orderIv":"","triggerPrice":"","takeProfit":"","stopLoss":"","triggerBy":"","tpTriggerBy":"","slTriggerBy":"","triggerDirection":0,"placeType":"","lastPriceOnCreated":"0.3679","closeOnTrigger":false,"reduceOnly":false,"smpGroup":0,"smpType":"None","smpOrderId":"","slLimitPrice":"0","tpLimitPrice":"0","tpslMode":"UNKNOWN","createType":"CreateByUser","marketUnit":"","createdTime":"1766436947940","updatedTime":"1766436947940","feeCurrency":"","closedPnl":"0","slippageTolerance":"0","slippageToleranceType":"UNKNOWN","cumFeeDetail":{}}]}"#;
        let order = PrivateMsg {
            id: String::from("108985347_ADAUSDT_140667095077548"),
            creation_time: 1766436947942,
            data: vec![OrderMsg {
                parent_order_link_id: None,
                rpi_taker_access: None,
                rpi_matched_qty: None,
                category: Category::Linear,
                order_id: String::from("ae802ad5-af70-4957-ba72-86ad7fc9c24d"),
                order_link_id: None,
                is_leverage: None,
                block_trade_id: None,
                symbol: String::from("ADAUSDT"),
                price: dec!(0.3862),
                broker_order_price: None,
                qty: dec!(15),
                side: Side::Buy,
                position_idx: PositionIdx::OneWay,
                order_status: OrderStatus::Filled,
                create_type: Some(CreateType::CreateByUser),
                cancel_type: CancelType::UNKNOWN,
                reject_reason: RejectReason::EcNoError,
                avg_price: Some(dec!(0.3679)),
                leaves_qty: Some(dec!(0)),
                leaves_value: Some(dec!(0)),
                cum_exec_qty: dec!(15),
                cum_exec_value: dec!(5.5185),
                cum_exec_fee: dec!(0.00303518),
                closed_pnl: dec!(0),
                fee_currency: None,
                time_in_force: TimeInForce::IOC,
                order_type: OrderType::Market,
                stop_order_type: None,
                oco_trigger_by: None,
                order_iv: None,
                market_unit: None,
                slippage_tolerance_type: Some(SlippageToleranceType::UNKNOWN),
                slippage_tolerance: Some(dec!(0)),
                trigger_price: None,
                take_profit: None,
                stop_loss: None,
                tpsl_mode: Some(TpslMode::UNKNOWN),
                tp_limit_price: Some(dec!(0)),
                sl_limit_price: Some(dec!(0)),
                tp_trigger_by: None,
                sl_trigger_by: None,
                trigger_direction: TriggerDirection::UNKNOWN,
                trigger_by: None,
                last_price_on_created: Some(dec!(0.3679)),
                reduce_only: false,
                close_on_trigger: false,
                place_type: None,
                smp_type: SmpType::None,
                smp_group: 0,
                smp_order_id: None,
                created_time: 1766436947940,
                updated_time: 1766436947940,
                cum_fee_detail: Some(serde_json::from_str(r#"{}"#).unwrap()),
            }],
        };
        let expected = IncomingMessage::Topic(TopicMessage::Order(order));

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_order3() {
        let json = r#"{"topic":"order","id":"108985347_ADAUSDT_140667102632416","creationTime":1766600379878,"data":[{"category":"linear","symbol":"ADAUSDT","orderId":"f0468cbc-ed2f-4fd7-9620-998f3e9f387c","orderLinkId":"BOT_LINK_ID-1","blockTradeId":"","side":"Buy","positionIdx":0,"orderStatus":"New","cancelType":"UNKNOWN","rejectReason":"EC_NoError","timeInForce":"GTC","isLeverage":"","price":"0.3539","qty":"15","avgPrice":"","leavesQty":"15","leavesValue":"5.3085","cumExecQty":"0","cumExecValue":"0","cumExecFee":"0","orderType":"Limit","stopOrderType":"","orderIv":"","triggerPrice":"","takeProfit":"","stopLoss":"","triggerBy":"","tpTriggerBy":"","slTriggerBy":"","triggerDirection":0,"placeType":"","lastPriceOnCreated":"0.355","closeOnTrigger":false,"reduceOnly":false,"smpGroup":0,"smpType":"None","smpOrderId":"","slLimitPrice":"0","tpLimitPrice":"0","tpslMode":"UNKNOWN","createType":"CreateByUser","marketUnit":"","createdTime":"1766600379876","updatedTime":"1766600379876","feeCurrency":"","closedPnl":"0","slippageTolerance":"0","slippageToleranceType":"UNKNOWN","cumFeeDetail":{}}]}"#;
        let order = PrivateMsg {
            id: String::from("108985347_ADAUSDT_140667102632416"),
            creation_time: 1766600379878,
            data: vec![OrderMsg {
                parent_order_link_id: None,
                rpi_taker_access: None,
                rpi_matched_qty: None,
                category: Category::Linear,
                order_id: String::from("f0468cbc-ed2f-4fd7-9620-998f3e9f387c"),
                order_link_id: Some(String::from("BOT_LINK_ID-1")),
                is_leverage: None,
                block_trade_id: None,
                symbol: String::from("ADAUSDT"),
                price: dec!(0.3539),
                broker_order_price: None,
                qty: dec!(15),
                side: Side::Buy,
                position_idx: PositionIdx::OneWay,
                order_status: OrderStatus::New,
                create_type: Some(CreateType::CreateByUser),
                cancel_type: CancelType::UNKNOWN,
                reject_reason: RejectReason::EcNoError,
                avg_price: None,
                leaves_qty: Some(dec!(15)),
                leaves_value: Some(dec!(5.3085)),
                cum_exec_qty: dec!(0),
                cum_exec_value: dec!(0),
                cum_exec_fee: dec!(0),
                closed_pnl: dec!(0),
                fee_currency: None,
                time_in_force: TimeInForce::GTC,
                order_type: OrderType::Limit,
                stop_order_type: None,
                oco_trigger_by: None,
                order_iv: None,
                market_unit: None,
                slippage_tolerance_type: Some(SlippageToleranceType::UNKNOWN),
                slippage_tolerance: Some(dec!(0)),
                trigger_price: None,
                take_profit: None,
                stop_loss: None,
                tpsl_mode: Some(TpslMode::UNKNOWN),
                tp_limit_price: Some(dec!(0)),
                sl_limit_price: Some(dec!(0)),
                tp_trigger_by: None,
                sl_trigger_by: None,
                trigger_direction: TriggerDirection::UNKNOWN,
                trigger_by: None,
                last_price_on_created: Some(dec!(0.355)),
                reduce_only: false,
                close_on_trigger: false,
                place_type: None, // "smpGroup":0,"smpType":"None","smpOrderId":"",
                smp_type: SmpType::None,
                smp_group: 0,
                smp_order_id: None,
                created_time: 1766600379876,
                updated_time: 1766600379876,
                cum_fee_detail: Some(serde_json::from_str(r#"{}"#).unwrap()),
            }],
        };
        let expected = IncomingMessage::Topic(TopicMessage::Order(order));

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_position() {
        let json = r#"{
            "id": "108985347_position_1765659601915",
            "topic": "position",
            "creationTime": 1765659601915,
            "data": [
                {
                    "positionIdx": 1,
                    "tradeMode": 0,
                    "riskId": 116,
                    "riskLimitValue": "200000",
                    "symbol": "ADAUSDT",
                    "side": "Buy",
                    "size": "18720",
                    "entryPrice": "0.41160027",
                    "sessionAvgPrice": "",
                    "leverage": "75",
                    "positionValue": "7705.157",
                    "positionBalance": "0",
                    "markPrice": "0.41",
                    "positionIM": "106.51735757",
                    "positionMM": "61.74535757",
                    "positionIMByMp": "106.51735757",
                    "positionMMByMp": "61.74535757",
                    "takeProfit": "0.4321",
                    "stopLoss": "0.3704",
                    "trailingStop": "0",
                    "unrealisedPnl": "-29.957",
                    "cumRealisedPnl": "-6712.87804378",
                    "curRealisedPnl": "-2.6317147",
                    "createdTime": "1714594321840",
                    "updatedTime": "1765645142548",
                    "tpslMode": "Full",
                    "liqPrice": "0.37000066",
                    "bustPrice": "",
                    "category": "linear",
                    "positionStatus": "Normal",
                    "adlRankIndicator": 2,
                    "autoAddMargin": 0,
                    "leverageSysUpdatedTime": "",
                    "mmrSysUpdatedTime": "",
                    "seq": 140667058318085,
                    "isReduceOnly": false
                },
                {
                    "positionIdx": 2,
                    "tradeMode": 0,
                    "riskId": 116,
                    "riskLimitValue": "200000",
                    "symbol": "ADAUSDT",
                    "side": "",
                    "size": "0",
                    "entryPrice": "0",
                    "sessionAvgPrice": "",
                    "leverage": "75",
                    "positionValue": "0",
                    "positionBalance": "0",
                    "markPrice": "0.41",
                    "positionIM": "",
                    "positionMM": "",
                    "positionIMByMp": "",
                    "positionMMByMp": "",
                    "takeProfit": "0",
                    "stopLoss": "0",
                    "trailingStop": "0",
                    "unrealisedPnl": "0",
                    "cumRealisedPnl": "1618.30675974",
                    "curRealisedPnl": "0",
                    "createdTime": "1714594321840",
                    "updatedTime": "1765046350698",
                    "tpslMode": "Full",
                    "liqPrice": "0",
                    "bustPrice": "",
                    "category": "linear",
                    "positionStatus": "Normal",
                    "adlRankIndicator": 0,
                    "autoAddMargin": 0,
                    "leverageSysUpdatedTime": "",
                    "mmrSysUpdatedTime": "",
                    "seq": 140667031311361,
                    "isReduceOnly": false
                }
            ]
        }"#;
        let position = PrivateMsg {
            id: String::from("108985347_position_1765659601915"),
            creation_time: 1765659601915,
            data: vec![
                PositionMsg {
                    category: Category::Linear,
                    symbol: String::from("ADAUSDT"),
                    side: Some(Side::Buy),
                    size: dec!(18720),
                    position_idx: PositionIdx::Buy,
                    position_value: dec!(7705.157),
                    risk_id: 116,
                    risk_limit_value: Some(dec!(200000)),
                    entry_price: dec!(0.41160027),
                    mark_price: dec!(0.41),
                    leverage: dec!(75),
                    auto_add_margin: false,
                    position_im: Some(dec!(106.51735757)),
                    position_mm: Some(dec!(61.74535757)),
                    position_im_by_mp: Some(dec!(106.51735757)),
                    position_mm_by_mp: Some(dec!(61.74535757)),
                    liq_price: Some(dec!(0.37000066)),
                    take_profit: dec!(0.4321),
                    stop_loss: dec!(0.3704),
                    trailing_stop: dec!(0),
                    unrealised_pnl: dec!(-29.957),
                    cur_realised_pnl: dec!(-2.6317147),
                    session_avg_price: None,
                    break_even_price: None,
                    net_delta_ratio: None,
                    open_time: None,
                    delta: None,
                    gamma: None,
                    vega: None,
                    theta: None,
                    cum_realised_pnl: dec!(-6712.87804378),
                    position_status: PositionStatus::Normal,
                    adl_rank_indicator: AdlRankIndicator::Two,
                    is_reduce_only: false,
                    mmr_sys_updated_time: None,
                    leverage_sys_updated_time: None,
                    created_time: 1714594321840,
                    updated_time: 1765645142548,
                    seq: 140667058318085,
                },
                PositionMsg {
                    category: Category::Linear,
                    symbol: String::from("ADAUSDT"),
                    side: None,
                    size: dec!(0),
                    position_idx: PositionIdx::Sell,
                    position_value: dec!(0),
                    risk_id: 116,
                    risk_limit_value: Some(dec!(200000)),
                    entry_price: dec!(0),
                    mark_price: dec!(0.41),
                    leverage: dec!(75),
                    auto_add_margin: false,
                    position_im: None,
                    position_mm: None,
                    position_im_by_mp: None,
                    position_mm_by_mp: None,
                    liq_price: Some(dec!(0)),
                    take_profit: dec!(0),
                    stop_loss: dec!(0),
                    trailing_stop: dec!(0),
                    unrealised_pnl: dec!(0),
                    cur_realised_pnl: dec!(0),
                    session_avg_price: None,
                    break_even_price: None,
                    net_delta_ratio: None,
                    open_time: None,
                    delta: None,
                    gamma: None,
                    vega: None,
                    theta: None,
                    cum_realised_pnl: dec!(1618.30675974),
                    position_status: PositionStatus::Normal,
                    adl_rank_indicator: AdlRankIndicator::Zero,
                    is_reduce_only: false,
                    mmr_sys_updated_time: None,
                    leverage_sys_updated_time: None,
                    created_time: 1714594321840,
                    updated_time: 1765046350698,
                    seq: 140667031311361,
                },
            ],
        };
        let expected = IncomingMessage::Topic(TopicMessage::Position(position));

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_position2() {
        let json = r#"{
            "id":"108985347_position_1766316605952",
            "topic":"position",
            "creationTime":1766316605952,
            "data":[
                {
                "positionIdx":1,
                "tradeMode":0,
                "riskId":116,
                "riskLimitValue":"200000",
                "symbol":"ADAUSDT",
                "side":"Buy",
                "size":"43",
                "entryPrice":"0.37293023",
                "sessionAvgPrice":"",
                "leverage":"75",
                "positionValue":"16.036",
                "positionBalance":"0",
                "markPrice":"0.3702",
                "positionIM":"0.22095025",
                "positionMM":"0.12809175",
                "positionIMByMp":"0.22095025",
                "positionMMByMp":"0.12809175",
                "takeProfit":"0",
                "stopLoss":"0",
                "trailingStop":"0",
                "unrealisedPnl":"-0.1174",
                "cumRealisedPnl":"-7547.8530836",
                "curRealisedPnl":"-0.00465061",
                "createdTime":"1714594321840",
                "updatedTime":"1766313370061",
                "tpslMode":"Full",
                "liqPrice":"",
                "bustPrice":"",
                "category":"linear",
                "positionStatus":"Normal",
                "adlRankIndicator":2,
                "autoAddMargin":0,
                "leverageSysUpdatedTime":"",
                "mmrSysUpdatedTime":"",
                "seq":140667089523042,
                "isReduceOnly":false
                },
                {
                "positionIdx":2,
                "tradeMode":0,
                "riskId":116,
                "riskLimitValue":"200000",
                "symbol":"ADAUSDT",
                "side":"",
                "size":"0",
                "entryPrice":"0",
                "sessionAvgPrice":"",
                "leverage":"75",
                "positionValue":"0",
                "positionBalance":"0",
                "markPrice":"0.3702",
                "positionIM":"",
                "positionMM":"",
                "positionIMByMp":"",
                "positionMMByMp":"",
                "takeProfit":"0",
                "stopLoss":"0",
                "trailingStop":"0",
                "unrealisedPnl":"0",
                "cumRealisedPnl":"1618.30675974",
                "curRealisedPnl":"0",
                "createdTime":"1714594321840",
                "updatedTime":"1765046350698",
                "tpslMode":"Full",
                "liqPrice":"0",
                "bustPrice":"",
                "category":"linear",
                "positionStatus":"Normal",
                "adlRankIndicator":0,
                "autoAddMargin":0,
                "leverageSysUpdatedTime":"",
                "mmrSysUpdatedTime":"",
                "seq":140667031311361,
                "isReduceOnly":false
                }
            ]
        }"#;
        let position = PrivateMsg {
            id: String::from("108985347_position_1766316605952"),
            creation_time: 1766316605952,
            data: vec![
                PositionMsg {
                    category: Category::Linear,
                    symbol: String::from("ADAUSDT"),
                    side: Some(Side::Buy),
                    size: dec!(43),
                    position_idx: PositionIdx::Buy,
                    position_value: dec!(16.036),
                    risk_id: 116,
                    risk_limit_value: Some(dec!(200000)),
                    entry_price: dec!(0.37293023),
                    mark_price: dec!(0.3702),
                    leverage: dec!(75),
                    auto_add_margin: false,
                    position_im: Some(dec!(0.22095025)),
                    position_mm: Some(dec!(0.12809175)),
                    position_im_by_mp: Some(dec!(0.22095025)),
                    position_mm_by_mp: Some(dec!(0.12809175)),
                    liq_price: None,
                    take_profit: dec!(0),
                    stop_loss: dec!(0),
                    trailing_stop: dec!(0),
                    unrealised_pnl: dec!(-0.1174),
                    cur_realised_pnl: dec!(-0.00465061),
                    session_avg_price: None,
                    break_even_price: None,
                    net_delta_ratio: None,
                    open_time: None,
                    delta: None,
                    gamma: None,
                    vega: None,
                    theta: None,
                    cum_realised_pnl: dec!(-7547.8530836),
                    position_status: PositionStatus::Normal,
                    adl_rank_indicator: AdlRankIndicator::Two,
                    is_reduce_only: false,
                    mmr_sys_updated_time: None,
                    leverage_sys_updated_time: None,
                    created_time: 1714594321840,
                    updated_time: 1766313370061,
                    seq: 140667089523042,
                },
                PositionMsg {
                    category: Category::Linear,
                    symbol: String::from("ADAUSDT"),
                    side: None,
                    size: dec!(0),
                    position_idx: PositionIdx::Sell,
                    position_value: dec!(0),
                    risk_id: 116,
                    risk_limit_value: Some(dec!(200000)),
                    entry_price: dec!(0),
                    mark_price: dec!(0.3702),
                    leverage: dec!(75),
                    auto_add_margin: false,
                    position_im: None,
                    position_mm: None,
                    position_im_by_mp: None,
                    position_mm_by_mp: None,
                    liq_price: Some(dec!(0)),
                    take_profit: dec!(0),
                    stop_loss: dec!(0),
                    trailing_stop: dec!(0),
                    unrealised_pnl: dec!(0),
                    cur_realised_pnl: dec!(0),
                    session_avg_price: None,
                    break_even_price: None,
                    net_delta_ratio: None,
                    open_time: None,
                    delta: None,
                    gamma: None,
                    vega: None,
                    theta: None,
                    cum_realised_pnl: dec!(1618.30675974),
                    position_status: PositionStatus::Normal,
                    adl_rank_indicator: AdlRankIndicator::Zero,
                    is_reduce_only: false,
                    mmr_sys_updated_time: None,
                    leverage_sys_updated_time: None,
                    created_time: 1714594321840,
                    updated_time: 1765046350698,
                    seq: 140667031311361,
                },
            ],
        };
        let expected = IncomingMessage::Topic(TopicMessage::Position(position));

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_wallet() {
        let json = r#"{
            "id": "592324d2bce751-ad38-48eb-8f42-4671d1fb4d4e",
            "topic": "wallet",
            "creationTime": 1700034722104,
            "data": [
                {
                    "accountIMRate": "0",
                    "accountIMRateByMp": "0",
                    "accountMMRate": "0",
                    "accountMMRateByMp": "0",
                    "totalEquity": "10262.91335023",
                    "totalWalletBalance": "9684.46297164",
                    "totalMarginBalance": "9684.46297164",
                    "totalAvailableBalance": "9556.6056555",
                    "totalPerpUPL": "0",
                    "totalInitialMargin": "0",
                    "totalInitialMarginByMp": "0",
                    "totalMaintenanceMargin": "0",
                    "totalMaintenanceMarginByMp": "0",
                    "coin": [
                        {
                            "coin": "BTC",
                            "equity": "0.00102964",
                            "usdValue": "36.70759517",
                            "walletBalance": "0.00102964",
                            "availableToWithdraw": "0.00102964",
                            "availableToBorrow": "",
                            "borrowAmount": "0",
                            "accruedInterest": "0",
                            "totalOrderIM": "",
                            "totalPositionIM": "",
                            "totalPositionMM": "",
                            "unrealisedPnl": "0",
                            "cumRealisedPnl": "-0.00000973",
                            "bonus": "0",
                            "collateralSwitch": true,
                            "marginCollateral": true,
                            "locked": "0",
                            "spotHedgingQty": "0.01592413",
                            "spotBorrow": "0"
                        }
                    ],
                    "accountLTV": "0",
                    "accountType": "UNIFIED"
                }
            ]
        }"#;
        let coin = WalletCoin {
            coin: String::from("BTC"),
            equity: dec!(0.00102964),
            usd_value: dec!(36.70759517),
            wallet_balance: dec!(0.00102964),
            locked: dec!(0),
            spot_hedging_qty: dec!(0.01592413),
            borrow_amount: dec!(0),
            accrued_interest: dec!(0),
            total_order_im: None,
            total_position_im: None,
            total_position_mm: None,
            unrealised_pnl: dec!(0),
            cum_realised_pnl: dec!(-0.00000973),
            bonus: dec!(0),
            collateral_switch: true,
            margin_collateral: true,
            spot_borrow: Some(dec!(0)),
            col_res: None,
        };
        let coin = HashMap::from([(Unique::unique_key(&coin), coin)]);
        let wallet = PrivateMsg {
            id: String::from("592324d2bce751-ad38-48eb-8f42-4671d1fb4d4e"),
            creation_time: 1700034722104,
            data: vec![WalletMsg {
                account_type: AccountType::UNIFIED,
                account_im_rate: dec!(0),
                account_im_rate_by_mp: dec!(0),
                account_mm_rate: dec!(0),
                account_mm_rate_by_mp: dec!(0),
                total_equity: dec!(10262.91335023),
                total_wallet_balance: dec!(9684.46297164),
                total_margin_balance: dec!(9684.46297164),
                total_available_balance: dec!(9556.6056555),
                total_perp_upl: dec!(0),
                total_initial_margin: dec!(0),
                total_initial_margin_by_mp: dec!(0),
                total_maintenance_margin: dec!(0),
                total_maintenance_margin_by_mp: dec!(0),
                coin,
            }],
        };
        let expected = IncomingMessage::Topic(TopicMessage::Wallet(wallet));

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_wallet2() {
        let json = r#"{
            "id":"108985347_wallet_1766318882965",
            "topic":"wallet",
            "creationTime":1766318882964,
            "data":[
                {
                "accountIMRate":"0.0007",
                "accountMMRate":"0.0004",
                "accountIMRateByMp":"0.0007",
                "accountMMRateByMp":"0.0004",
                "totalEquity":"102.7094181",
                "totalWalletBalance":"102.16591975",
                "totalMarginBalance":"102.16591975",
                "totalAvailableBalance":"102.09402758",
                "totalPerpUPL":"0",
                "totalInitialMargin":"0.07189217",
                "totalMaintenanceMargin":"0.04166941",
                "totalInitialMarginByMp":"0.07189217",
                "totalMaintenanceMarginByMp":"0.04166941",
                "coin":[
                    {
                    "coin":"USDT",
                    "equity":"75.5601152",
                    "usdValue":"75.53450032",
                    "walletBalance":"75.5601152",
                    "availableToWithdraw":"",
                    "availableToBorrow":"",
                    "borrowAmount":"0",
                    "accruedInterest":"0",
                    "totalOrderIM":"0",
                    "totalPositionIM":"0.07191655",
                    "totalPositionMM":"0.04168355",
                    "unrealisedPnl":"0",
                    "cumRealisedPnl":"36163.8134634",
                    "bonus":"0",
                    "collateralSwitch":true,
                    "marginCollateral":true,
                    "locked":"0",
                    "spotHedgingQty":"0"
                    }
                ],
                "accountLTV":"0",
                "accountType":"UNIFIED"
                }
            ]
            }"#;
        let coin = WalletCoin {
            coin: String::from("USDT"),
            equity: dec!(75.5601152),
            usd_value: dec!(75.53450032),
            wallet_balance: dec!(75.5601152),
            locked: dec!(0),
            spot_hedging_qty: dec!(0),
            borrow_amount: dec!(0),
            accrued_interest: dec!(0),
            total_order_im: Some(dec!(0)),
            total_position_im: Some(dec!(0.07191655)),
            total_position_mm: Some(dec!(0.04168355)),
            unrealised_pnl: dec!(0),
            cum_realised_pnl: dec!(36163.8134634),
            bonus: dec!(0),
            collateral_switch: true,
            margin_collateral: true,
            spot_borrow: None,
            col_res: None,
        };
        let coin = HashMap::from([(Unique::unique_key(&coin), coin)]);
        let wallet = PrivateMsg {
            id: String::from("108985347_wallet_1766318882965"),
            creation_time: 1766318882964,
            data: vec![WalletMsg {
                account_type: AccountType::UNIFIED,
                account_im_rate: dec!(0.0007),
                account_im_rate_by_mp: dec!(0.0007),
                account_mm_rate: dec!(0.0004),
                account_mm_rate_by_mp: dec!(0.0004),
                total_equity: dec!(102.7094181),
                total_wallet_balance: dec!(102.16591975),
                total_margin_balance: dec!(102.16591975),
                total_available_balance: dec!(102.09402758),
                total_perp_upl: dec!(0),
                total_initial_margin: dec!(0.07189217),
                total_initial_margin_by_mp: dec!(0.07189217),
                total_maintenance_margin: dec!(0.04166941),
                total_maintenance_margin_by_mp: dec!(0.04166941),
                coin,
            }],
        };
        let expected = IncomingMessage::Topic(TopicMessage::Wallet(wallet));

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn deserialize_incoming_message_execution() {
        let json = r#"{
            "topic": "execution",
            "id": "386825804_BTCUSDT_140612148849382",
            "creationTime": 1746270400355,
            "data": [
                {
                    "category": "linear",
                    "symbol": "BTCUSDT",
                    "closedSize": "0.5",
                    "execFee": "26.3725275",
                    "execId": "0ab1bdf7-4219-438b-b30a-32ec863018f7",
                    "execPrice": "95900.1",
                    "execQty": "0.5",
                    "execType": "Trade",
                    "execValue": "47950.05",
                    "feeRate": "0.00055",
                    "tradeIv": "",
                    "markIv": "",
                    "blockTradeId": "",
                    "markPrice": "95901.48",
                    "indexPrice": "",
                    "underlyingPrice": "",
                    "leavesQty": "0",
                    "orderId": "9aac161b-8ed6-450d-9cab-c5cc67c21784",
                    "orderLinkId": "",
                    "orderPrice": "94942.5",
                    "orderQty": "0.5",
                    "orderType": "Market",
                    "stopOrderType": "UNKNOWN",
                    "side": "Sell",
                    "execTime": "1746270400353",
                    "isLeverage": "0",
                    "isMaker": false,
                    "seq": 140612148849382,
                    "marketUnit": "",
                    "execPnl": "0.05",
                    "createType": "CreateByUser",
                    "extraFees":[{"feeCoin":"USDT","feeType":"GST","subFeeType":"IND_GST","feeRate":"0.0000675","fee":"0.006403779"}],
                    "feeCurrency": "USDT"
                }
            ]
        }"#;
        let execution = PrivateMsg {
            id: String::from("386825804_BTCUSDT_140612148849382"),
            creation_time: 1746270400355,
            data: vec![ExecutionMsg {
                category: Category::Linear,
                symbol: String::from("BTCUSDT"),
                market_unit: None,
                is_leverage: false,
                order_id: String::from("9aac161b-8ed6-450d-9cab-c5cc67c21784"),
                order_link_id: None,
                side: Side::Sell,
                order_price: dec!(94942.5),
                order_qty: dec!(0.5),
                leaves_qty: dec!(0),
                create_type: CreateType::CreateByUser,
                order_type: OrderType::Market,
                stop_order_type: StopOrderType::UNKNOWN,
                exec_fee: dec!(26.3725275),
                exec_id: String::from("0ab1bdf7-4219-438b-b30a-32ec863018f7"),
                exec_price: dec!(95900.1),
                exec_qty: dec!(0.5),
                exec_pnl: dec!(0.05),
                exec_type: ExecType::Trade,
                exec_value: dec!(47950.05),
                exec_time: 1746270400353,
                is_maker: false,
                fee_rate: dec!(0.00055),
                trade_iv: None,
                mark_iv: None,
                mark_price: dec!(95901.48),
                index_price: None,
                underlying_price: None,
                block_trade_id: None,
                closed_size: dec!(0.5),
                extra_fees: Some(vec![ExtraFee {
                    fee_coin: String::from("USDT"),
                    fee_type: ExtraFeeType::Gst,
                    sub_fee_type: ExtraSubFeeType::IndGst,
                    fee_rate: dec!(0.0000675),
                    fee: dec!(0.006403779),
                }]),
                seq: 140612148849382,
                fee_currency: String::from("USDT"),
            }],
        };
        let expected = IncomingMessage::Topic(TopicMessage::Execution(execution));

        let message = parse(json);

        assert_eq!(expected, message);
    }

    #[test]
    fn from_json_reports_fields_the_sdk_does_not_model() {
        let ticker = r#"{"topic":"tickers.BTCUSDT","type":"snapshot","ts":1,"cs":2,"data":{"symbol":"BTCUSDT","tickDirection":"PlusTick","price24hPcnt":"0","lastPrice":"1","prevPrice24h":"1","highPrice24h":"1","lowPrice24h":"1","prevPrice1h":"1","markPrice":"1","indexPrice":"1","openInterest":"1","openInterestValue":"1","turnover24h":"1","volume24h":"1","nextFundingTime":"1","fundingRate":"0","bid1Price":"1","bid1Size":"1","ask1Price":"1","ask1Size":"1","newField":1},"extra":true}"#;
        let (message, ignored) = crate::serde::unmodelled_in(|| IncomingMessage::from_json(ticker));
        message.unwrap();
        assert_eq!(
            ignored,
            [
                "TickerSnapshot: linear.newField",
                "Frame<TickerSnapshot>: extra"
            ]
        );

        let dcp = r#"{"topic":"dcp.future","id":"1","creationTime":1,"data":{"product":"OPTIONS","dcpStatus":"ON","timeWindow":10,"updatedAt":"1","new":1}}"#;
        let (message, ignored) = crate::serde::unmodelled_in(|| IncomingMessage::from_json(dcp));
        message.unwrap();
        assert_eq!(ignored, ["PrivateFrame<DcpMsg>: data.new"]);
    }

    #[test]
    fn deserialize_recognizes_topics_with_a_suffix_like_from_json() {
        let item = r#"{"category":"linear","symbol":"BTCUSDT","execId":"1","execPrice":"1","execQty":"1","orderId":"1","isMaker":false,"orderLinkId":"","side":"Buy","execTime":"1","seq":1}"#;
        for topic in ["execution.fast", "execution.fast.linear", "fastExecution"] {
            let json = format!(r#"{{"topic":"{topic}","creationTime":1,"data":[{item}]}}"#);
            let fast = IncomingMessage::from_json(&json).unwrap();
            assert!(
                matches!(fast, IncomingMessage::Topic(TopicMessage::FastExecution(_))),
                "{topic}"
            );
            let derived: IncomingMessage = strict(|| deserialize_json(&json).unwrap());
            assert_eq!(fast, derived, "{topic}");
        }

        let dcp = r#"{"topic":"dcp.future","id":"1","creationTime":1,"data":{"product":"DERIVATIVES","dcpStatus":"ON","timeWindow":10,"updatedAt":"1"}}"#;
        let derived: IncomingMessage = strict(|| deserialize_json(dcp).unwrap());
        assert_eq!(IncomingMessage::from_json(dcp).unwrap(), derived);
    }

    #[test]
    fn spot_and_option_trades_have_no_tick_direction() {
        // Shapes seen on the mainnet spot and option streams (2026-11-29).
        let spot = r#"{"topic":"publicTrade.BTCUSDT","ts":1795981571702,"type":"snapshot","data":[{"i":"2290000001285974550","T":1795981571700,"p":"60411","v":"0.009","S":"Buy","s":"BTCUSDT","BT":false,"RPI":false,"seq":119242583000}]}"#;
        let IncomingMessage::Trade(TradeMsg::Snapshot { data, .. }) = parse(spot) else {
            panic!("not a trade");
        };
        assert_eq!(data[0].tick_direction, None);

        // An empty `L` means the same as a missing one.
        let empty = spot.replace(r#""BT":false"#, r#""L":"","BT":false"#);
        let IncomingMessage::Trade(TradeMsg::Snapshot { data, .. }) = parse(&empty) else {
            panic!("not a trade");
        };
        assert_eq!(data[0].tick_direction, None);

        let option = r#"{"id":"publicTrade.BTC-82592568224-1795981619135","topic":"publicTrade.BTC","ts":1795981619135,"type":"snapshot","data":[{"T":1795981619071,"s":"BTC-1DEC26-61250-P-USDT","S":"Buy","v":"0.01","p":"1255","i":"e3ff5aa0-887e-5","BT":false,"RPI":false,"mP":"1250","iP":"60400","mIv":"0.45","iv":"0.46","seq":1}]}"#;
        let IncomingMessage::Trade(TradeMsg::Snapshot { id, data, .. }) = parse(option) else {
            panic!("not a trade");
        };
        assert!(id.is_some());
        assert_eq!(data[0].mark_iv.as_deref(), Some("0.45"));
    }

    #[test]
    fn option_orderbook_carries_a_message_id() {
        let json = r#"{"id":"orderbook.25.BTC-24SEP27-10000-P-USDT-82592404102-1795981595530","topic":"orderbook.25.BTC-24SEP27-10000-P-USDT","ts":1795981595530,"type":"snapshot","data":{"s":"BTC-24SEP27-10000-P-USDT","b":[["95","0.02"]],"a":[["145","0.01"]],"u":1,"seq":2},"cts":1795981595000}"#;
        let IncomingMessage::Orderbook(OrderbookMsg::Snapshot { id, .. }) = parse(json) else {
            panic!("not an order book snapshot");
        };
        assert!(id.is_some());
    }

    #[test]
    fn from_json_recognizes_topic_with_category_suffix() {
        let json = r#"{
            "id": "5923240c6880ab-c59f-420b-9adb-3639adc9dd90",
            "topic": "order.option",
            "creationTime": 1672364262474,
            "data": [
                {
                    "symbol": "ETH-30DEC22-1400-C",
                    "orderId": "5cf98598-39a7-459e-97bf-76ca765ee020",
                    "side": "Sell",
                    "orderType": "Market",
                    "cancelType": "UNKNOWN",
                    "price": "72.5",
                    "qty": "1",
                    "orderIv": "",
                    "timeInForce": "IOC",
                    "orderStatus": "Filled",
                    "orderLinkId": "",
                    "lastPriceOnCreated": "",
                    "reduceOnly": false,
                    "leavesQty": "",
                    "leavesValue": "",
                    "cumExecQty": "1",
                    "cumExecValue": "75",
                    "avgPrice": "75",
                    "blockTradeId": "",
                    "positionIdx": 0,
                    "cumExecFee": "0.358635",
                    "closedPnl": "0",
                    "createdTime": "1672364262444",
                    "updatedTime": "1672364262457",
                    "rejectReason": "EC_NoError",
                    "stopOrderType": "",
                    "tpslMode": "",
                    "triggerPrice": "",
                    "takeProfit": "",
                    "stopLoss": "",
                    "tpTriggerBy": "",
                    "slTriggerBy": "",
                    "tpLimitPrice": "",
                    "slLimitPrice": "",
                    "triggerDirection": 0,
                    "triggerBy": "",
                    "closeOnTrigger": false,
                    "category": "option",
                    "placeType": "price",
                    "smpType": "None",
                    "smpGroup": 0,
                    "smpOrderId": "",
                    "feeCurrency": "",
                    "cumFeeDetail": {
                        "MNT": "0.00242968"
                    }
                }
            ]
        }"#;

        let message = IncomingMessage::from_json(json).unwrap();

        assert!(matches!(
            message,
            IncomingMessage::Topic(TopicMessage::Order(PrivateMsg { ref data, .. })) if data.len() == 1
        ));
    }

    #[test]
    fn from_json_error_describes_the_problem_instead_of_untagged_mismatch() {
        let json = r#"{
            "topic":"orderbook.50.BTCUSDT",
            "type":"delta",
            "ts":1687940967466,
            "data":{"s":"BTCUSDT","b":[["abc","30.028"]],"a":[],"u":1,"seq":1},
            "cts":1687940967464
        }"#;

        let fast = IncomingMessage::from_json(json).unwrap_err().to_string();
        let untagged = deserialize_json::<IncomingMessage>(json)
            .unwrap_err()
            .to_string();

        assert!(untagged.contains("did not match any variant"), "{untagged}");
        assert!(!fast.contains("did not match any variant"), "{fast}");
    }

    #[test]
    fn from_json_error_points_at_the_offending_field() {
        let json = r#"{
            "topic":"orderbook.50.BTCUSDT",
            "type":"delta",
            "ts":1687940967466,
            "data":{"s":"BTCUSDT","b":[["30247.20","30.028"],["abc","1"]],"a":[],"u":1,"seq":1},
            "cts":1687940967464
        }"#;

        let err = IncomingMessage::from_json(json).unwrap_err();

        assert!(
            err.path().to_string().starts_with("data.b[1]"),
            "unexpected path: {}",
            err.path()
        );
    }

    #[test]
    fn execution_with_empty_extra_fees_string() {
        let json = r#"{
            "topic": "execution",
            "id": "386825804_BTCUSDT_140612148849382",
            "creationTime": 1746270400355,
            "data": [
                {
                    "category": "linear",
                    "symbol": "BTCUSDT",
                    "closedSize": "0.5",
                    "execFee": "26.3725275",
                    "execId": "0ab1bdf7-4219-438b-b30a-32ec863018f7",
                    "execPrice": "95900.1",
                    "execQty": "0.5",
                    "execType": "Trade",
                    "execValue": "47950.05",
                    "feeRate": "0.00055",
                    "tradeIv": "",
                    "markIv": "",
                    "blockTradeId": "",
                    "markPrice": "95901.48",
                    "indexPrice": "",
                    "underlyingPrice": "",
                    "leavesQty": "0",
                    "orderId": "9aac161b-8ed6-450d-9cab-c5cc67c21784",
                    "orderLinkId": "",
                    "orderPrice": "94942.5",
                    "orderQty": "0.5",
                    "orderType": "Market",
                    "stopOrderType": "UNKNOWN",
                    "side": "Sell",
                    "execTime": "1746270400353",
                    "isLeverage": "0",
                    "isMaker": false,
                    "seq": 140612148849382,
                    "marketUnit": "",
                    "execPnl": "0.05",
                    "createType": "CreateByUser",
                    "extraFees":"",
                    "feeCurrency": "USDT"
                }
            ]
        }"#;

        let message = parse(json);

        let IncomingMessage::Topic(TopicMessage::Execution(msg)) = message else {
            panic!("not an execution: {message:?}");
        };
        assert_eq!(msg.data[0].extra_fees, None);
    }

    #[test]
    fn heartbeat_replies_of_every_stream_are_recognized() {
        let replies = [
            // Spot, linear and inverse public streams.
            r#"{"success":true,"ret_msg":"pong","conn_id":"0970e817","op":"ping"}"#,
            // Option and spread public streams: no conn_id, no success.
            r#"{"args":["1672916271846"],"op":"pong"}"#,
            // Private streams.
            r#"{"req_id":"test","op":"pong","args":["1675418560633"],"conn_id":"cfcb4ocs"}"#,
            // Order entry stream.
            r#"{"reqId":"1","retCode":0,"retMsg":"OK","op":"pong","connId":"cnt5leec"}"#,
        ];

        for json in replies {
            let message = IncomingMessage::from_json(json).unwrap();
            assert!(message.is_ping() || message.is_pong(), "{json}");
        }
    }

    #[test]
    fn order_entry_replies_are_trade_replies() {
        let auth = r#"{"retCode":0,"retMsg":"OK","op":"auth","connId":"cnt5leec0hvan15eukcg-2t"}"#;
        let order = r#"{
            "reqId":"test-005","retCode":0,"retMsg":"OK","op":"order.create",
            "data":{"orderId":"a4c1718e-fe53-4659-a118-1f6ecce04ad9","orderLinkId":""},
            "retExtInfo":{},
            "header":{"X-Bapi-Limit":"10","X-Bapi-Limit-Status":"9",
                      "X-Bapi-Limit-Reset-Timestamp":"1711001595208",
                      "Traceid":"38b7977b430f9bd228f4b19724794dfd","Timenow":"1711001595209"},
            "connId":"cnt5leec0hvan15eukcg-2v"
        }"#;

        let IncomingMessage::TradeReply(auth) = IncomingMessage::from_json(auth).unwrap() else {
            panic!("auth reply is not a TradeReply");
        };
        assert_eq!((auth.op.as_str(), auth.ret_code), ("auth", 0));

        let IncomingMessage::TradeReply(order) = IncomingMessage::from_json(order).unwrap() else {
            panic!("order reply is not a TradeReply");
        };
        assert_eq!(order.req_id.as_deref(), Some("test-005"));
        assert_eq!(
            order.data.unwrap()["orderId"],
            "a4c1718e-fe53-4659-a118-1f6ecce04ad9"
        );
        let header = order.header.unwrap();
        assert_eq!((header.limit, header.limit_status), (Some(10), Some(9)));
        assert_eq!(header.time_now, Some(1711001595209));
    }
}
