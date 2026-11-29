use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, DeserializeOwned, Visitor, value::CowStrDeserializer},
};
use serde_json::value::RawValue;
use std::{
    any::type_name,
    borrow::Cow,
    cell::RefCell,
    collections::{HashMap, HashSet},
    fmt::{self, Write as _},
    hash::Hash,
    sync::{LazyLock, Mutex},
};

pub fn empty_string_as_none<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct OptVisitor<T>(std::marker::PhantomData<T>);

    impl<'de, T> Visitor<'de> for OptVisitor<T>
    where
        T: Deserialize<'de>,
    {
        type Value = Option<T>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("null, empty string, or a valid value")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_some<D>(self, d: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            let cow = Cow::<str>::deserialize(d)?;

            if cow.is_empty() {
                return Ok(None);
            }

            T::deserialize(CowStrDeserializer::<D::Error>::new(cow)).map(Some)
        }
    }

    deserializer.deserialize_option(OptVisitor(std::marker::PhantomData))
}

/// `Option<Vec<T>>` for fields that Bybit sends either as an array or as
/// an empty string (`""` -> `None`).
pub fn empty_string_or_vec<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr<T> {
        Vec(Vec<T>),
        Str(String),
    }

    match Option::<Repr<T>>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Repr::Vec(v)) => Ok(Some(v)),
        Some(Repr::Str(s)) if s.is_empty() => Ok(None),
        Some(Repr::Str(s)) => Err(de::Error::custom(format!(
            "expected an array or an empty string, got {s:?}"
        ))),
    }
}

/// `Decimal` that Bybit may send as `""` (e.g. fields of a position
/// placeholder without a position): `""` -> 0.
pub fn decimal_or_zero<'de, D>(deserializer: D) -> Result<rust_decimal::Decimal, D::Error>
where
    D: Deserializer<'de>,
{
    let s = Cow::<str>::deserialize(deserializer)?;
    if s.is_empty() {
        return Ok(rust_decimal::Decimal::ZERO);
    }
    s.parse().map_err(de::Error::custom)
}

/// Millisecond timestamp sent as a string that may be empty: `""` -> 0.
pub fn timestamp_or_zero<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr<'a> {
        Number(u64),
        #[serde(borrow)]
        Str(Cow<'a, str>),
    }
    match Repr::deserialize(deserializer)? {
        Repr::Number(n) => Ok(n),
        Repr::Str(s) if s.is_empty() => Ok(0),
        Repr::Str(s) => s.parse().map_err(de::Error::custom),
    }
}

/// An integer code that Bybit sends either as a number or as a string,
/// as its decimal text.
pub fn int_or_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    struct CodeVisitor;

    impl Visitor<'_> for CodeVisitor {
        type Value = String;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("an integer or a string")
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<String, E> {
            Ok(v.to_string())
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<String, E> {
            Ok(v.to_string())
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<String, E> {
            Ok(v.to_owned())
        }
    }

    deserializer.deserialize_any(CodeVisitor)
}

/// Optional millisecond timestamp that Bybit sends as a number, a numeric
/// string, an RFC 3339 UTC date time (`"2025-12-26T08:00:00Z"`, e.g.
/// `deliveryTime` of a futures ticker) or `""` (`None`).
pub fn option_timestamp_or_datetime<'de, D>(
    deserializer: D,
) -> Result<Option<crate::Timestamp>, D::Error>
where
    D: Deserializer<'de>,
{
    struct TimestampVisitor;

    impl<'de> Visitor<'de> for TimestampVisitor {
        type Value = Option<crate::Timestamp>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a millisecond timestamp or an RFC 3339 UTC date time")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            d.deserialize_any(self)
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            u64::try_from(v).map(Some).map_err(E::custom)
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            if v.is_empty() {
                return Ok(None);
            }
            if let Ok(ms) = v.parse() {
                return Ok(Some(ms));
            }
            parse_utc_datetime(v)
                .map(Some)
                .ok_or_else(|| E::custom(format!("invalid timestamp: {v:?}")))
        }
    }

    deserializer.deserialize_option(TimestampVisitor)
}

/// `YYYY-MM-DDTHH:MM:SS[.fff]Z` as milliseconds since the Unix epoch.
fn parse_utc_datetime(s: &str) -> Option<crate::Timestamp> {
    let s = s.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut date = date.splitn(3, '-').map(str::parse::<i64>);
    let (y, m, d) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let (time, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut time = time.splitn(3, ':').map(str::parse::<i64>);
    let (hh, mm, ss) = (time.next()?.ok()?, time.next()?.ok()?, time.next()?.ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let ms: i64 = match frac.len() {
        0 => 0,
        _ => format!("{frac:0<3}")[..3].parse().ok()?,
    };
    // Days from 1970-01-01 to y-m-d (proleptic Gregorian calendar).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(((days * 24 + hh) * 60 + mm) * 60_000 + ss * 1000 + ms).ok()
}

pub fn int_to_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let n = i64::deserialize(deserializer)?;
    match n {
        1 => Ok(true),
        0 => Ok(false),
        other => Err(serde::de::Error::custom(format!(
            "invalid boolean integer: {other}"
        ))),
    }
}

pub fn string_to_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    match s.as_str() {
        "1" => Ok(true),
        "0" => Ok(false),
        other => Err(serde::de::Error::custom(format!(
            "invalid boolean string: {other}"
        ))),
    }
}

pub fn string_to_option_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt.as_deref() {
        Some("1") => Ok(Some(true)),
        Some("0") => Ok(Some(false)),
        Some("") | None => Ok(None),
        Some(other) => Err(serde::de::Error::custom(format!(
            "invalid boolean string: {other}"
        ))),
    }
}

/// Parse a Bybit payload as `T`.
///
/// Fields `T` doesn't model are ignored, so a field Bybit adds doesn't
/// break the SDK; each one is reported once per process with
/// `tracing::warn!` (see [`report_unmodelled`]).
pub fn deserialize_json<'de, T>(
    json: &'de str,
) -> Result<T, serde_path_to_error::Error<serde_json::Error>>
where
    T: Deserialize<'de>,
{
    let (result, unmodelled) = deserialize_tracking(json);
    if result.is_ok() {
        for (type_name, field) in &unmodelled {
            report_unmodelled(type_name, field);
            #[cfg(test)]
            test_sink::push(type_name, field);
        }
    }
    result
}

/// A field the SDK ignored: the type that ignored it and the path inside
/// that type.
#[doc(hidden)]
pub type Unmodelled = Vec<(&'static str, String)>;

/// Parse `json` as `T` and collect every field ignored on the way, with
/// array indices collapsed (`list[].newField`). Enums implemented with
/// [`internally_tagged!`] and [`untagged!`] report the fields of their
/// variants too.
fn deserialize_tracking<'de, T>(
    json: &'de str,
) -> (
    Result<T, serde_path_to_error::Error<serde_json::Error>>,
    Unmodelled,
)
where
    T: Deserialize<'de>,
{
    scoped(|| {
        let deserializer = &mut serde_json::Deserializer::from_str(json);
        let mut track = |path: serde_ignored::Path| record(type_name::<T>(), field_path(&path));
        let deserializer = serde_ignored::Deserializer::new(deserializer, &mut track);

        serde_path_to_error::deserialize(deserializer)
    })
}

thread_local! {
    /// One collector per parse in progress on this thread; nested parses
    /// (an `untagged!` variant attempt) push their own.
    static COLLECTORS: RefCell<Vec<Unmodelled>> = const { RefCell::new(Vec::new()) };
}

/// Run `f` with a fresh collector and return what it collected.
#[doc(hidden)]
pub fn scoped<R>(f: impl FnOnce() -> R) -> (R, Unmodelled) {
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            COLLECTORS.with_borrow_mut(|c| c.pop());
        }
    }

    COLLECTORS.with_borrow_mut(|c| c.push(Vec::new()));
    let _pop = Pop;
    let result = f();
    let collected = COLLECTORS.with_borrow_mut(|c| c.last_mut().map(std::mem::take));
    (result, collected.unwrap_or_default())
}

/// Note an ignored field in the innermost collector. Outside
/// [`deserialize_json`] (a caller using `serde_json` directly) there is
/// none and the field is dropped.
fn record(type_name: &'static str, field: String) {
    if is_known_deprecated(type_name, &field) {
        return;
    }
    COLLECTORS.with_borrow_mut(|c| {
        if let Some(current) = c.last_mut()
            && !current.iter().any(|(t, f)| *t == type_name && *f == field)
        {
            current.push((type_name, field));
        }
    });
}

/// Fields Bybit still sends but documents as deprecated, so the SDK leaves
/// them out on purpose: `(owners, field)`. An owner is a type (`Position`)
/// or a variant of an [`internally_tagged!`] enum (`TopicMessage:position`).
/// They are not reported, since an SDK update would not add them.
const KNOWN_DEPRECATED: &[(&[&str], &str)] = &[
    // Get Position Info and the `position` stream.
    (
        &["Position", "PositionMsg", "TopicMessage:position"],
        "tpslMode",
    ),
    (
        &["Position", "PositionMsg", "TopicMessage:position"],
        "bustPrice",
    ),
    (
        &["Position", "PositionMsg", "TopicMessage:position"],
        "positionBalance",
    ),
    (
        &["Position", "PositionMsg", "TopicMessage:position"],
        "tradeMode",
    ),
    // Get Wallet Balance and the `wallet` stream.
    (
        &["WalletBalance", "WalletMsg", "TopicMessage:wallet"],
        "accountLTV",
    ),
    (
        &["WalletBalance", "WalletMsg", "TopicMessage:wallet"],
        "availableToBorrow",
    ),
    (
        &["WalletBalance", "WalletMsg", "TopicMessage:wallet"],
        "availableToWithdraw",
    ),
    (
        &["WalletBalance", "WalletMsg", "TopicMessage:wallet"],
        "free",
    ),
    // Get Account Info.
    (&["AccountInfo"], "dcpStatus"),
    (&["AccountInfo"], "timeWindow"),
    (&["AccountInfo"], "smpGroup"),
    // Get Coin Info.
    (&["CoinInfoResult"], "remainAmount"),
    // Get API Key Information.
    (&["APIKeyInformation"], "unified"),
    (&["APIKeyInformation"], "NFT"),
];

/// Whether `field` (a path such as `result.list[].tpslMode`) is in
/// [`KNOWN_DEPRECATED`] for a type named in `type_name` (which may be
/// generic, e.g. `Resp<CursorPagination<Position>>`).
fn is_known_deprecated(type_name: &str, field: &str) -> bool {
    let leaf = field.rsplit('.').next().unwrap_or(field);
    let named = |ident: &str| {
        type_name
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|i| i == ident)
    };
    KNOWN_DEPRECATED.iter().any(|(owners, name)| {
        *name == leaf
            && owners.iter().any(|owner| match owner.split_once(':') {
                Some((enum_name, tag)) => {
                    named(enum_name)
                        && field
                            .strip_prefix(tag)
                            .is_some_and(|rest| rest.starts_with('.'))
                }
                None => named(owner),
            })
    })
}

/// Move fields collected by [`scoped`] into the enclosing collector.
#[doc(hidden)]
pub fn record_all(unmodelled: Unmodelled) {
    for (type_name, field) in unmodelled {
        record(type_name, field);
    }
}

/// A JSON object as its keys and the raw text of each value, borrowed from
/// a buffered payload: what [`internally_tagged!`] and [`untagged!`] look
/// at before choosing a variant.
///
/// The payload is buffered as text (`Box<RawValue>`, one copy) and the
/// chosen variant re-parses it; serde's own buffer (`Content`) isn't public,
/// and a `serde_json::Value` tree costs an allocation per key and string.
#[doc(hidden)]
pub struct RawObject<'a> {
    fields: Vec<(Cow<'a, str>, &'a RawValue)>,
}

impl<'a> RawObject<'a> {
    /// The fields of `raw`, or `None` when it isn't an object.
    pub fn parse(raw: &'a RawValue) -> Option<Self> {
        if !raw.get().trim_start().starts_with('{') {
            return None;
        }
        let fields = serde_json::from_str::<Fields<'a>>(raw.get()).ok()?.0;
        Some(Self { fields })
    }

    pub fn has(&self, key: &str) -> bool {
        self.fields.iter().any(|(k, _)| k == key)
    }

    /// `{"tag": <tag>, "value": {<other fields>}}` and the raw tag, for an
    /// internally tagged payload; `None` without `key`. That adjacently
    /// tagged form is what the enum's private copy reads without buffering.
    pub fn adjacent(&self, key: &str) -> Option<(String, &'a str)> {
        let (_, tag) = self.fields.iter().find(|(k, _)| k == key)?;
        let len: usize = self
            .fields
            .iter()
            .map(|(k, v)| k.len() + v.get().len() + 4)
            .sum();
        let mut text = String::with_capacity(len + 24);
        text.push_str(r#"{"tag":"#);
        text.push_str(tag.get());
        text.push_str(r#","value":{"#);
        let mut first = true;
        for (k, v) in &self.fields {
            if k == key {
                continue;
            }
            if !first {
                text.push(',');
            }
            first = false;
            push_json_string(&mut text, k);
            text.push(':');
            text.push_str(v.get());
        }
        text.push_str("}}");
        Some((text, tag.get()))
    }
}

/// `{"tag": <raw tag>}`: what a unit variant (or `#[serde(other)]`) parses.
#[doc(hidden)]
pub fn unit_variant(raw_tag: &str) -> String {
    format!(r#"{{"tag":{raw_tag}}}"#)
}

/// Append `s` as a JSON string.
fn push_json_string(out: &mut String, s: &str) {
    if s.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20) {
        out.push_str(&serde_json::to_string(s).unwrap_or_default());
    } else {
        out.push('"');
        out.push_str(s);
        out.push('"');
    }
}

/// `(key, raw value)` pairs of a JSON object, keys borrowed when they have
/// no escapes.
struct Fields<'a>(Vec<(Cow<'a, str>, &'a RawValue)>);

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::MapAccess;

        struct Key<'de>(Cow<'de, str>);
        impl<'de> Deserialize<'de> for Key<'de> {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct KeyVisitor;
                impl<'de> Visitor<'de> for KeyVisitor {
                    type Value = Key<'de>;
                    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                        f.write_str("an object key")
                    }
                    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Key<'de>, E> {
                        Ok(Key(Cow::Borrowed(v)))
                    }
                    fn visit_str<E>(self, v: &str) -> Result<Key<'de>, E> {
                        Ok(Key(Cow::Owned(v.to_owned())))
                    }
                }
                deserializer.deserialize_str(KeyVisitor)
            }
        }

        struct FieldsVisitor;
        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = Fields<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Fields<'de>, A::Error> {
                let mut fields = Vec::with_capacity(map.size_hint().unwrap_or(16));
                while let Some((Key(k), v)) = map.next_entry::<Key<'de>, &'de RawValue>()? {
                    fields.push((k, v));
                }
                Ok(Fields(fields))
            }
        }
        deserializer.deserialize_map(FieldsVisitor)
    }
}

/// Parse `json` as `T`, a variant of the untagged enum `owner`, collecting
/// what it ignores. On success the fields join the enclosing collector; on
/// failure they are dropped, so a variant `untagged!` tries and rejects
/// reports nothing.
#[doc(hidden)]
pub fn attempt<T: DeserializeOwned>(owner: &'static str, json: &str) -> Option<T> {
    let (result, collected) = scoped(|| {
        let mut track = |path: serde_ignored::Path| record(owner, field_path(&path));
        let deserializer = &mut serde_json::Deserializer::from_str(json);
        T::deserialize(serde_ignored::Deserializer::new(deserializer, &mut track))
    });
    let parsed = result.ok()?;
    record_all(collected);
    Some(parsed)
}

/// Parse `json` as `T`, the variant `label` of `owner` chosen by the
/// caller, collecting what it ignores as `<label>.<field>`. Unlike [`attempt`] the error is returned, with
/// the path of the offending field.
#[doc(hidden)]
pub fn variant<T: DeserializeOwned>(
    owner: &'static str,
    label: &str,
    json: &str,
) -> Result<T, String> {
    let (result, collected) = scoped(|| {
        let mut track =
            |path: serde_ignored::Path| record(owner, format!("{label}.{}", field_path(&path)));
        let deserializer = &mut serde_json::Deserializer::from_str(json);
        serde_path_to_error::deserialize(serde_ignored::Deserializer::new(deserializer, &mut track))
    });
    let parsed = result.map_err(|e| e.to_string())?;
    record_all(collected);
    Ok(parsed)
}

/// Record a field ignored inside a variant of an `internally_tagged!` enum:
/// `value.newField` becomes `<tag>.newField`.
#[doc(hidden)]
pub fn record_variant(type_name: &'static str, raw_tag: &str, path: &serde_ignored::Path) {
    let field = field_path(path);
    let field = match field.strip_prefix("value") {
        Some(rest) => {
            let tag =
                serde_json::from_str::<String>(raw_tag).unwrap_or_else(|_| raw_tag.to_owned());
            format!("{tag}{rest}")
        }
        None => field,
    };
    record(type_name, field);
}

/// Defines an internally tagged enum whose `Deserialize` reports the fields
/// Bybit adds inside a variant. serde's own internally tagged derive
/// buffers the payload before choosing the variant, and `serde_ignored`
/// can't see into the buffer.
///
/// The enum is written as usual inside the macro, without `Deserialize` in
/// its derives and without the tag attribute:
///
/// ```ignore
/// crate::serde::internally_tagged! {
///     tag = "category", remote = "KLine";
///     #[derive(Debug, PartialEq)]
///     pub enum KLine { ... }
/// }
/// ```
///
/// Container options go after `remote`: `serde(rename_all = "...")`.
///
/// The `Deserialize` impl rewrites `{"e": "trade", ...}` as
/// `{"tag": "linear", "value": {...}}` and parses it with a private
/// adjacently tagged copy of the enum, which serde reads without
/// buffering. The enum itself also derives `Deserialize` with
/// `remote = "Self"`: that keeps its serde attributes valid and gives it an
/// inherent `deserialize` with the plain internally tagged behaviour.
macro_rules! internally_tagged {
    (
        tag = $tag:literal, remote = $remote:literal $(, serde($($container:tt)*))?;
        $(#[$attr:meta])*
        $vis:vis enum $name:ident { $($body:tt)* }
    ) => {
        $(#[$attr])*
        #[derive(::serde::Deserialize)]
        #[serde(remote = "Self", tag = $tag $(, $($container)*)?)]
        $vis enum $name { $($body)* }

        const _: () = {
            #[derive(::serde::Deserialize)]
            #[serde(remote = $remote, tag = "tag", content = "value" $(, $($container)*)?)]
            #[allow(dead_code, clippy::large_enum_variant)]
            enum Adjacent { $($body)* }

            impl<'de> ::serde::Deserialize<'de> for $name {
                fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                    use ::serde::de::Error as _;

                    let raw = <Box<::serde_json::value::RawValue>>::deserialize(deserializer)?;
                    let object = $crate::serde::RawObject::parse(&raw)
                        .ok_or_else(|| D::Error::custom(concat!("expected an object with `", $tag, "`")))?;
                    let (json, raw_tag) =
                        object.adjacent($tag).ok_or_else(|| D::Error::missing_field($tag))?;
                    let type_name = ::std::any::type_name::<$name>();
                    let mut track = |path: ::serde_ignored::Path| {
                        $crate::serde::record_variant(type_name, raw_tag, &path)
                    };
                    let (parsed, unmodelled) = $crate::serde::scoped(|| {
                        let deserializer = &mut ::serde_json::Deserializer::from_str(&json);
                        Adjacent::deserialize(::serde_ignored::Deserializer::new(deserializer, &mut track))
                    });
                    match parsed {
                        Ok(parsed) => {
                            $crate::serde::record_all(unmodelled);
                            Ok(parsed)
                        }
                        // A unit variant, `#[serde(other)]` included, takes no
                        // content: tried only when the variant with content fails.
                        Err(err) => ::serde_json::from_str::<::serde_json::Value>(&$crate::serde::unit_variant(raw_tag))
                            .and_then(Adjacent::deserialize)
                            .map_err(|_| D::Error::custom(err)),
                    }
                }
            }
        };
    };
}
pub(crate) use internally_tagged;

/// `Deserialize` for an untagged enum of newtype variants: each variant is
/// tried in order, as `#[serde(untagged)]` does, and only the fields the
/// chosen variant ignores are reported.
///
/// `Variant(Type) if "key"` skips the variant unless the object has `key`:
/// a cheap check for frames on a hot path, where every rejected attempt
/// costs a parse and an error.
///
/// ```ignore
/// #[derive(Debug)] // no Deserialize, no #[serde(untagged)]
/// pub enum OneOrMany { One(Item), Many(Vec<Item>) }
/// crate::serde::untagged!(OneOrMany { One(Item), Many(Vec<Item>) });
/// ```
macro_rules! untagged {
    ($ty:ident { $($variant:ident($inner:ty) $(if $key:literal)?),+ $(,)? }) => {
        impl<'de> ::serde::Deserialize<'de> for $ty {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                use ::serde::de::Error as _;

                let raw = <Box<::serde_json::value::RawValue>>::deserialize(deserializer)?;
                #[allow(unused_variables)]
                let object = $crate::serde::RawObject::parse(&raw);
                $(
                    if true $(&& object.as_ref().is_some_and(|o| o.has($key)))?
                        && let Some(inner) =
                            $crate::serde::attempt::<$inner>(::std::any::type_name::<Self>(), raw.get())
                    {
                        return Ok(Self::$variant(inner));
                    }
                )+
                Err(D::Error::custom(concat!(
                    "data did not match any variant of untagged enum ",
                    stringify!($ty)
                )))
            }
        }
    };
}
pub(crate) use untagged;

/// For the crate's strict fixture tests: parse `json` as `T` and list
/// every field ignored anywhere inside, without logging. A field of `T`
/// itself is its path (`list[].newField`); one inside an enum variant is
/// prefixed with the enum (`InstrumentsInfo: linear.newField`).
#[doc(hidden)]
pub fn unmodelled_fields<T: DeserializeOwned>(json: &str) -> Result<(T, Vec<String>), String> {
    let (result, unmodelled) = deserialize_tracking::<T>(json);
    let value = result.map_err(|e| e.to_string())?;
    let fields = unmodelled
        .into_iter()
        .map(|(owner, field)| {
            if owner == type_name::<T>() {
                field
            } else {
                format!("{}: {field}", short_type_name(owner))
            }
        })
        .collect();
    Ok((value, fields))
}

/// `alloc::vec::Vec<bybit::http::Ticker>` as `Vec<Ticker>`.
fn short_type_name(name: &str) -> String {
    let mut out = String::new();
    let mut segment = String::new();
    for c in name.chars() {
        if c.is_alphanumeric() || c == '_' || c == ':' {
            segment.push(c);
        } else {
            out.push_str(segment.rsplit("::").next().unwrap_or_default());
            segment.clear();
            out.push(c);
        }
    }
    out.push_str(segment.rsplit("::").next().unwrap_or_default());
    out
}

/// `list.0.newField` as `list[].newField`, so one new field in a list of
/// 500 instruments is one report.
fn field_path(path: &serde_ignored::Path) -> String {
    use serde_ignored::Path;

    fn write(out: &mut String, path: &Path) {
        match path {
            Path::Root => {}
            Path::Seq { parent, .. } => {
                write(out, parent);
                out.push_str("[]");
            }
            Path::Map { parent, key } => {
                write(out, parent);
                if !out.is_empty() {
                    out.push('.');
                }
                let _ = write!(out, "{key}");
            }
            Path::Some { parent }
            | Path::NewtypeStruct { parent }
            | Path::NewtypeVariant { parent } => write(out, parent),
        }
    }

    let mut out = String::new();
    write(&mut out, path);
    if out.is_empty() {
        out.push('?');
    }
    out
}

/// Test-only copy of every report, before deduplication: what [`strict`]
/// checks. It sees everything that goes through [`deserialize_json`] on
/// this thread, nested calls included (e.g. the several parses of
/// `IncomingMessage::from_json`).
#[cfg(test)]
mod test_sink {
    use std::cell::RefCell;

    thread_local! {
        static SINK: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    pub fn push(type_name: &str, field: &str) {
        SINK.with_borrow_mut(|sink| {
            if let Some(sink) = sink {
                sink.push(format!("{}: {field}", super::short_type_name(type_name)));
            }
        });
    }

    /// Run `f` and return the fields reported while it ran.
    pub fn collect<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
        let outer = SINK.with_borrow_mut(|sink| sink.replace(Vec::new()));
        let result = f();
        let collected = SINK.with_borrow_mut(|sink| std::mem::replace(sink, outer));
        (result, collected.unwrap_or_default())
    }
}

/// For the crate's strict fixture tests: run `f` (which parses through
/// [`deserialize_json`]) and fail if any field was ignored on the way.
#[cfg(test)]
#[track_caller]
pub fn strict<R>(f: impl FnOnce() -> R) -> R {
    let (result, ignored) = test_sink::collect(f);
    assert!(ignored.is_empty(), "fields not modelled: {ignored:?}");
    result
}

/// Run `f` and return the fields [`deserialize_json`] reported meanwhile.
#[cfg(test)]
pub fn unmodelled_in<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
    test_sink::collect(f)
}

/// At most this many distinct fields are remembered (and reported).
const MAX_REPORTED: usize = 256;

static REPORTED: LazyLock<Mutex<HashSet<(&'static str, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Warn, once per `(type, field)` per process, that Bybit sent a field
/// this SDK version doesn't model. The value is dropped; nothing else
/// changes, so the warning only says the SDK is behind the API and an
/// update may expose the field.
///
/// Returns whether this call logged.
fn report_unmodelled(type_name: &'static str, field: &str) -> bool {
    let mut reported = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
    if reported.len() >= MAX_REPORTED || reported.contains(&(type_name, field.to_owned())) {
        return false;
    }
    reported.insert((type_name, field.to_owned()));
    drop(reported);
    tracing::warn!(
        r#type = type_name,
        field,
        "Bybit sent a field this SDK version does not model; it is ignored"
    );
    true
}

/// [`deserialize_json`] for a payload already buffered as a
/// `serde_json::Value` (e.g. `data` of an order entry reply), so that its
/// unmodelled fields are reported too.
pub fn deserialize_value<T>(
    value: serde_json::Value,
) -> Result<T, serde_path_to_error::Error<serde_json::Error>>
where
    T: DeserializeOwned,
{
    deserialize_json(&value.to_string())
}

/// Parse only the fields of `json` that `T` names, e.g. the envelope that
/// picks the message type: the rest is skipped on purpose and not reported.
#[inline]
pub fn peek_json<'de, T>(json: &'de str) -> Result<T, serde_path_to_error::Error<serde_json::Error>>
where
    T: Deserialize<'de>,
{
    let deserializer = &mut serde_json::Deserializer::from_str(json);

    serde_path_to_error::deserialize(deserializer)
}

#[inline]
pub fn serialize_json<T>(msg: &T) -> serde_json::Result<String>
where
    T: ?Sized + Serialize,
{
    serde_json::to_string(msg)
}

#[inline]
pub fn serialize_query<T>(msg: &T) -> Result<String, serde_urlencoded::ser::Error>
where
    T: ?Sized + Serialize,
{
    serde_urlencoded::to_string(msg)
}

pub trait Unique<Q>
where
    Q: Hash + Eq,
{
    fn unique_key(&self) -> Q;
}

pub fn hash_map<'de, D, Q, T>(deserializer: D) -> Result<HashMap<Q, T>, D::Error>
where
    D: Deserializer<'de>,
    Q: Hash + Eq,
    T: Deserialize<'de> + Unique<Q>,
{
    let mut map = HashMap::new();
    for item in Vec::<T>::deserialize(deserializer)? {
        map.insert(item.unique_key(), item);
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct Info {
        list: Vec<Item>,
        server: Option<Server>,
    }

    #[derive(Debug, PartialEq, Deserialize)]
    struct Item {
        p: u64,
    }

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct Server {
        time: u64,
    }

    /// `Type: path`, with the module path of the type dropped.
    fn fields(unmodelled: &Unmodelled) -> Vec<String> {
        unmodelled
            .iter()
            .map(|(t, f)| format!("{}: {f}", short_type_name(t)))
            .collect()
    }

    internally_tagged! {
        tag = "category", remote = "Event";
        #[derive(Debug, PartialEq)]
        enum Event {
            #[serde(rename = "item")]
            Item(Item),
            #[serde(rename = "lot", rename_all = "camelCase")]
            Lot { step_size: u64 },
            #[serde(rename = "ping")]
            Ping,
            #[serde(other)]
            Unknown,
        }
    }

    #[derive(Debug, PartialEq)]
    enum OneOrMany {
        One(Item),
        Many(Vec<Item>),
    }
    untagged!(OneOrMany { One(Item), Many(Vec<Item>) });

    #[derive(Debug, PartialEq, Deserialize)]
    struct Envelope {
        events: Vec<Event>,
        data: OneOrMany,
    }

    #[test]
    fn internally_tagged_parses_every_variant_kind() {
        let parse = |json| deserialize_json::<Event>(json).unwrap();
        assert_eq!(
            parse(r#"{"category":"item","p":1}"#),
            Event::Item(Item { p: 1 })
        );
        assert_eq!(
            parse(r#"{"stepSize":2,"category":"lot"}"#),
            Event::Lot { step_size: 2 }
        );
        assert_eq!(parse(r#"{"category":"ping"}"#), Event::Ping);
        assert_eq!(parse(r#"{"category":"new","x":1}"#), Event::Unknown);
        assert!(deserialize_json::<Event>(r#"{"p":1}"#).is_err());
        assert!(deserialize_json::<Event>(r#"{"category":"item"}"#).is_err());
    }

    #[test]
    fn inherent_deserialize_keeps_the_internally_tagged_format() {
        let mut de = serde_json::Deserializer::from_str(r#"{"category":"item","p":1}"#);
        assert_eq!(
            Event::deserialize(&mut de).unwrap(),
            Event::Item(Item { p: 1 })
        );
    }

    #[test]
    fn untagged_tries_variants_in_order() {
        let parse = |json| deserialize_json::<OneOrMany>(json).unwrap();
        assert_eq!(parse(r#"{"p":1}"#), OneOrMany::One(Item { p: 1 }));
        assert_eq!(parse(r#"[{"p":1}]"#), OneOrMany::Many(vec![Item { p: 1 }]));
        let err = deserialize_json::<OneOrMany>(r#""x""#).unwrap_err();
        assert!(err.to_string().contains("untagged enum OneOrMany"), "{err}");
    }

    #[test]
    fn fields_inside_enum_variants_are_collected() {
        let json = r#"{
            "events": [
                {"category": "item", "p": 1, "new": 1},
                {"category": "lot", "stepSize": 1, "other": 2},
                {"category": "unknownEvent", "x": 1}
            ],
            "data": [{"p": 1, "many": true}]
        }"#;
        let (parsed, unmodelled) = deserialize_tracking::<Envelope>(json);
        parsed.unwrap();
        assert_eq!(
            fields(&unmodelled),
            ["Event: item.new", "Event: lot.other", "OneOrMany: [].many"]
        );
    }

    #[test]
    fn a_rejected_untagged_variant_reports_nothing() {
        #[derive(Debug, PartialEq, Deserialize)]
        struct Full {
            p: u64,
            q: u64,
        }
        #[derive(Debug, PartialEq)]
        enum FullOrMini {
            Full(Full),
            Mini(Item),
        }
        untagged!(FullOrMini { Full(Full), Mini(Item) });

        // `Full` fails on the missing `q` after it ignored `extra`; only
        // `Mini`'s view counts.
        let (parsed, unmodelled) = deserialize_tracking::<FullOrMini>(r#"{"p":1,"extra":1}"#);
        assert_eq!(parsed.unwrap(), FullOrMini::Mini(Item { p: 1 }));
        assert_eq!(fields(&unmodelled), ["FullOrMini: extra"]);
    }

    #[test]
    fn nothing_is_collected_outside_deserialize_json() {
        let _: Envelope = serde_json::from_str(
            r#"{"events":[{"category":"item","p":1,"new":1}],"data":{"p":1}}"#,
        )
        .unwrap();
        COLLECTORS.with_borrow(|c| assert!(c.is_empty()));
    }

    #[test]
    fn unmodelled_fields_are_collected_once_with_collapsed_indices() {
        let json = r#"{
            "list": [{"p": 1, "new": 1}, {"p": 2, "new": 2}],
            "server": {"time": 1, "zone": "UTC"},
            "top": true
        }"#;
        let (info, unmodelled) = deserialize_tracking::<Info>(json);
        assert_eq!(info.unwrap().list.len(), 2);
        assert_eq!(
            fields(&unmodelled),
            ["Info: list[].new", "Info: server.zone", "Info: top"]
        );
    }

    #[test]
    fn modelled_payload_reports_nothing() {
        let (info, unmodelled) = deserialize_tracking::<Info>(r#"{"list":[{"p":1}]}"#);
        info.unwrap();
        assert!(unmodelled.is_empty());
    }

    #[test]
    fn unmodelled_field_is_reported_once_per_type() {
        assert!(report_unmodelled("serde::tests::A", "x"));
        assert!(!report_unmodelled("serde::tests::A", "x"));
        assert!(report_unmodelled("serde::tests::B", "x"));
    }

    #[test]
    fn the_test_sink_sees_nested_parses() {
        let (_, ignored) = unmodelled_in(|| {
            let _: Info = deserialize_json(r#"{"list":[],"a":1}"#).unwrap();
            let _: Info = deserialize_json(r#"{"list":[],"b":1}"#).unwrap();
        });
        assert_eq!(ignored, ["Info: a", "Info: b"]);
    }

    #[test]
    fn timestamps_and_utc_date_times() {
        #[derive(Deserialize)]
        struct T {
            #[serde(default, deserialize_with = "option_timestamp_or_datetime")]
            t: Option<crate::Timestamp>,
        }
        let parse = |json: &str| deserialize_json::<T>(json).unwrap().t;
        assert_eq!(
            parse(r#"{"t":"2025-12-26T08:00:00Z"}"#),
            Some(1766736000000)
        );
        assert_eq!(parse(r#"{"t":"1970-01-01T00:00:00.5Z"}"#), Some(500));
        assert_eq!(
            parse(r#"{"t":"2024-02-29T23:59:59.999Z"}"#),
            Some(1709251199999)
        );
        assert_eq!(parse(r#"{"t":1766736000000}"#), Some(1766736000000));
        assert_eq!(parse(r#"{"t":"1766736000000"}"#), Some(1766736000000));
        assert_eq!(parse(r#"{"t":""}"#), None);
        assert_eq!(parse(r#"{"t":null}"#), None);
        assert_eq!(parse(r#"{}"#), None);
        assert!(deserialize_json::<T>(r#"{"t":"2025-13-01T00:00:00Z"}"#).is_err());
    }

    #[test]
    fn known_deprecated_fields_are_not_reported() {
        use crate::{
            http::{CursorPagination, Position},
            ws::TopicMessage,
        };
        type Resp = crate::http::Resp<CursorPagination<Position>>;
        let name = type_name::<Resp>();
        assert!(is_known_deprecated(name, "result.list[].tpslMode"));
        // Only for the types that carry it.
        assert!(!is_known_deprecated(type_name::<Info>(), "list[].tpslMode"));
        // A variant of an enum is named by its tag.
        let topic = type_name::<TopicMessage>();
        assert!(is_known_deprecated(topic, "position.data[].tpslMode"));
        assert!(!is_known_deprecated(topic, "order.data[].tpslMode"));
    }

    #[test]
    fn deserialize_value_reports_like_deserialize_json() {
        let value = serde_json::json!({"list": [], "extra": 1});
        let (info, ignored) = unmodelled_in(|| deserialize_value::<Info>(value).unwrap());
        assert!(info.list.is_empty());
        assert_eq!(ignored, ["Info: extra"]);
    }

    #[test]
    fn deserialize_with_empty_string_as_none() {
        #[derive(PartialEq, Deserialize, Debug)]
        enum MassageType {
            Type,
        }
        #[derive(PartialEq, Deserialize, Debug)]
        struct Massage {
            #[serde(default, deserialize_with = "empty_string_as_none")]
            pub enum1: Option<MassageType>,
            #[serde(default, deserialize_with = "empty_string_as_none")]
            pub enum2: Option<MassageType>,
            #[serde(default, deserialize_with = "empty_string_as_none")]
            pub enum3: Option<MassageType>,
            #[serde(default, deserialize_with = "empty_string_as_none")]
            pub enum4: Option<MassageType>,
            #[serde(default, deserialize_with = "empty_string_as_none")]
            pub str1: Option<String>,
            #[serde(default, deserialize_with = "empty_string_as_none")]
            pub str2: Option<String>,
            #[serde(default, deserialize_with = "empty_string_as_none")]
            pub str3: Option<String>,
            #[serde(default, deserialize_with = "empty_string_as_none")]
            pub str4: Option<String>,
        }
        let json = r#"{
            "enum2": null,
            "enum3": "",
            "enum4": "Type",
            "str2": null,
            "str3": "",
            "str4": "string"
        }"#;
        let expected = Massage {
            enum1: None,                        // missing field
            enum2: None,                        // null value
            enum3: None,                        // empty string
            enum4: Some(MassageType::Type),     // correct enum
            str1: None,                         // missing field
            str2: None,                         // null value
            str3: None,                         // empty string
            str4: Some(String::from("string")), // correct string
        };

        let message = deserialize_json(json).unwrap();

        assert_eq!(expected, message);
    }
}
