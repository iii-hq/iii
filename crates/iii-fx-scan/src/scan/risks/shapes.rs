// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The calls of `std` and of a few crates that no effect can be in, by the type of their receiver.
//!
//! ```text
//! envelopes.len()          `let envelopes: Vec<Event>`: a value in memory
//! client.len()             the scan does not know the type: it can ask a server
//! raw.strip_prefix(..)     only a text has this method
//! rows.iter().map(save)    `save` runs: the list looks at it as at a call of `save`
//! ```
//!
//! An entry of the lists reads or changes a value in memory. It touches no file, no socket, no
//! process and no lock. A type comes from what the code writes (see `held::shape`), and goes from
//! call to call: `rows.first()` of a `Vec<Row>` is an `Option<Row>`.

use super::super::held::shape::{Shape, has_cfg};
use super::super::held::{Binding, enclosing_item};
use super::*;

/// The type of an expression with more parts in one another is not known.
const MOST_DEEP: usize = 100;

/// The methods of a value in memory, by its type: the ones that only read it, and the ones that
/// change it or give a `&mut` to it.
const OF_TYPES: [(&str, &str, &str); 39] = [
    ("()", "clone", ""),
    (
        "Atomic",
        "as_ptr into_inner load",
        "compare_exchange compare_exchange_weak fetch_add fetch_and fetch_max fetch_min fetch_nand \
         fetch_or fetch_sub fetch_update fetch_xor get_mut store swap",
    ),
    (
        "Cell",
        "borrow get into_inner try_borrow",
        "borrow_mut get_mut try_borrow_mut",
    ),
    (
        "CallRequest",
        "action dispatch metadata namespace timeout",
        "",
    ),
    (
        "DateTime",
        "checked_add_signed checked_sub_signed date date_naive day duration_since elapsed format hour \
         minute month naive_local naive_utc nanosecond ordinal second signed_duration_since time \
         timestamp timestamp_micros timestamp_millis timestamp_nanos_opt timestamp_subsec_millis \
         timestamp_subsec_nanos timezone to_rfc2822 to_rfc3339 to_rfc3339_opts to_utc weekday \
         with_day with_hour with_minute with_nanosecond with_second with_timezone year",
        "",
    ),
    ("DirEntry", "file_name path", ""),
    (
        "Duration",
        "as_micros as_nanos as_secs_f32 div_f64 is_zero mul_f64 num_days num_hours num_microseconds \
         num_milliseconds num_minutes num_nanoseconds num_seconds subsec_micros subsec_millis \
         subsec_nanos to_std",
        "",
    ),
    (
        "Entry",
        "key",
        "and_modify or_default or_insert or_insert_with or_insert_with_key",
    ),
    (
        "Error",
        "chain classify column downcast_ref get_ref is is_data is_eof is_io is_syntax kind line \
         raw_os_error root_cause source",
        "",
    ),
    (
        "Formatter",
        "alternate fill precision sign_plus width",
        "debug_list debug_map debug_set debug_struct debug_tuple entries entry field finish \
         finish_non_exhaustive pad pad_integral write_char write_fmt write_str",
    ),
    (
        "Instant",
        "checked_duration_since duration_since elapsed into_std saturating_duration_since",
        "",
    ),
    // `into_error()` lets go of the writer, which can write its rest again. `into_inner()` tried the
    // same write on the line that made this error.
    ("IntoInnerError", "error into_error", ""),
    ("JsonMap", MAP, MAP_CHANGES),
    ("Lock", LOCK, "get_mut"),
    ("Map", MAP, MAP_CHANGES),
    ("Metadata", "is_dir is_file is_symlink len", ""),
    ("Number", "as_i128 as_u128 is_f64 is_i64 is_u64", ""),
    (
        "OpenOptions",
        "",
        "append create create_new custom_flags mode read truncate write",
    ),
    (
        "Option",
        "and and_then as_deref as_ref cloned copied expect filter flatten inspect into_iter is_none \
         is_none_or is_some is_some_and iter map map_or map_or_else ok_or ok_or_else or or_else \
         transpose unwrap unwrap_or unwrap_or_default unwrap_or_else xor zip",
        "as_deref_mut as_mut get_or_insert get_or_insert_with iter_mut",
    ),
    (
        "Ordering",
        "is_eq is_ge is_gt is_le is_lt is_ne reverse then then_with",
        "",
    ),
    (
        "OsStr",
        "as_encoded_bytes as_os_str display eq_ignore_ascii_case into_string is_ascii is_empty len \
         to_ascii_lowercase to_os_string to_str to_string_lossy",
        "clear push",
    ),
    (
        "Path",
        "ancestors as_os_str as_path components display ends_with extension file_name file_stem \
         has_root into_os_string is_absolute is_relative iter join parent starts_with strip_prefix \
         to_path_buf to_str to_string_lossy with_extension with_file_name",
        "pop push set_extension set_file_name",
    ),
    (
        "RedisError",
        "category code detail is_connection_dropped is_io_error is_timeout kind",
        "",
    ),
    (
        "Result",
        "and and_then as_deref as_ref cloned copied err expect expect_err inspect inspect_err \
         into_iter is_err is_err_and is_ok is_ok_and iter map map_err map_or map_or_else ok or \
         or_else transpose unwrap unwrap_err unwrap_or unwrap_or_default unwrap_or_else",
        "as_mut iter_mut",
    ),
    (
        "Set",
        "contains difference get intersection into_iter is_disjoint is_empty is_subset is_superset \
         iter len symmetric_difference union",
        "",
    ),
    (
        "Url",
        "as_str fragment has_host host host_str join password path path_segments port \
         port_or_known_default query query_pairs scheme username",
        "set_password set_username",
    ),
    (
        "Value",
        "as_array as_bool as_f64 as_i64 as_null as_number as_object as_str as_u64 get is_array \
         is_boolean is_f64 is_i64 is_null is_number is_object is_string is_u64 pointer",
        "as_array_mut as_object_mut get_mut pointer_mut",
    ),
    (
        "Vec",
        "as_slice back binary_search binary_search_by binary_search_by_key capacity chunks \
         chunks_exact concat contains ends_with first front get into_iter is_empty iter join last \
         len rsplit rsplitn split split_at split_first split_inclusive split_last splitn starts_with to_vec windows",
        "append as_mut_slice extend_from_slice first_mut get_mut iter_mut last_mut push push_back \
         push_front reserve reverse sort sort_by sort_by_cached_key sort_by_key sort_unstable \
         sort_unstable_by sort_unstable_by_key",
    ),
    ("bool", "then then_some", ""),
    (
        "char",
        "eq_ignore_ascii_case is_alphabetic is_alphanumeric is_ascii is_ascii_alphabetic \
         is_ascii_alphanumeric is_ascii_control is_ascii_digit is_ascii_hexdigit is_ascii_lowercase \
         is_ascii_punctuation is_ascii_uppercase is_ascii_whitespace is_control is_digit \
         is_lowercase is_numeric is_uppercase is_whitespace len_utf8 to_ascii_lowercase \
         to_ascii_uppercase to_digit to_lowercase to_uppercase",
        "",
    ),
    // The macro takes no first value, so no code runs before the closure. A `thread_local!` has one.
    ("TaskLocal", "try_with with", ""),
    ("parking_lot Lock", LOCK, "get_mut"),
    ("tokio Lock", LOCK, "get_mut"),
    ("pg Row", "columns is_empty len", ""),
    ("pg Type", "kind name oid schema", ""),
    (
        "float",
        "abs ceil clamp cos exp floor fract hypot is_finite is_infinite is_nan is_sign_negative ln \
         log10 log2 max min mul_add powf powi round signum sin sqrt tan to_bits total_cmp trunc",
        "",
    ),
    (
        "int",
        "abs checked_neg checked_next_power_of_two checked_pow checked_rem checked_shl checked_shr \
         clamp count_ones count_zeros div_ceil div_euclid get ilog10 ilog2 is_negative is_positive \
         is_power_of_two isqrt leading_zeros max midpoint min next_multiple_of next_power_of_two \
         overflowing_add overflowing_mul overflowing_sub pow rem_euclid rotate_left rotate_right \
         saturating_pow signum to_be_bytes to_le_bytes to_ne_bytes trailing_zeros unsigned_abs \
         wrapping_mul wrapping_neg",
        "",
    ),
    (
        "iterator",
        "chain cloned collect copied count cycle enumerate filter filter_map flat_map flatten fold \
         for_each fuse inspect last map map_while max max_by max_by_key min min_by min_by_key \
         partition peekable product reduce rev skip skip_while step_by sum take_while unzip zip",
        "all any by_ref find find_map next next_back nth peek position rfind rposition try_fold \
         try_for_each",
    ),
    (
        "str",
        "as_bytes as_str bytes capacity char_indices chars contains ends_with eq_ignore_ascii_case \
         find get into_boxed_str into_bytes into_string is_ascii is_char_boundary is_empty len \
         lines matches parse repeat replacen rfind rsplit rsplit_once rsplitn split \
         split_ascii_whitespace split_at split_inclusive split_once split_terminator \
         split_whitespace splitn starts_with strip_prefix strip_suffix to_ascii_lowercase \
         to_ascii_uppercase to_lowercase to_uppercase trim trim_end trim_end_matches trim_matches \
         trim_start trim_start_matches",
        "clear insert insert_str make_ascii_lowercase make_ascii_uppercase pop push push_str remove \
         replace reserve truncate",
    ),
];
const MAP: &str = "contains_key first_key_value get get_key_value into_iter into_keys into_values \
                   is_empty iter keys last_key_value len range values";
const MAP_CHANGES: &str = "entry get_mut iter_mut values_mut";
const LOCK: &str = "into_inner is_poisoned lock read try_lock try_read try_write write";
/// These end the life of a value in the collection, and its `Drop` can do anything. So they are known
/// only for a type with none (see [`File::is_plain`]).
const ENDS: &str = "clear drain extend insert pop pop_back pop_first pop_front \
                    pop_last remove remove_entry replace retain split_off swap_remove take truncate";
/// The methods that only read a value in memory. No client of a server has one with such a name, so
/// they are known for a receiver that the scan does not know.
const BY_NAME: &str = "
    abs_diff as_bool as_bytes as_deref as_f64 as_i64 as_millis as_secs as_secs_f64 as_slice
    as_str as_u64 char_indices chars checked_add checked_div checked_mul checked_sub cloned column_count
    columns_ref contains copied elapsed eq_ignore_ascii_case err expect into_error into_owned is_alphabetic is_alphanumeric is_ascii is_ascii_alphabetic
    is_ascii_alphanumeric is_ascii_control is_ascii_digit is_ascii_hexdigit is_ascii_lowercase
    is_ascii_punctuation is_ascii_uppercase is_ascii_whitespace is_err is_err_and is_io_error is_none
    is_none_or is_ok is_ok_and is_some is_some_and is_whitespace map_or map_or_else ok ok_or ok_or_else
    rsplit_once saturating_add saturating_mul saturating_sub split split_once split_whitespace strip_prefix
    strip_suffix to_ascii_lowercase to_ascii_uppercase to_lowercase to_string_lossy to_uppercase trim
    trim_end trim_end_matches trim_matches trim_start trim_start_matches unwrap unwrap_or
    unwrap_or_default unwrap_or_else wrapping_add wrapping_sub";
/// The methods of the traits of `std` that each type can have. One of the worker is in
/// `Scan::implicit`.
const OF_TRAITS: &str = "as_ref clone cmp eq into ne partial_cmp to_owned to_string try_into";
/// The functions of the traits of `std` that make a value of the type.
const MAKERS: &str = "default from try_from";
/// They run a function that they get, or a pattern, which can be a function.
const RUN_CODE: &str = "
    all and_modify and_then any binary_search_by binary_search_by_key contains ends_with fetch_update
    filter filter_map find find_map flat_map fold for_each get_or_insert_with inspect inspect_err
    is_err_and is_none_or is_ok_and is_some_and map map_err map_or map_or_else map_while matches max_by
    max_by_key min_by min_by_key ok_or_else or_else or_insert_with or_insert_with_key partition position
    reduce replace replacen retain rfind rposition rsplit rsplit_once rsplitn skip_while sort_by
    sort_by_cached_key sort_by_key sort_unstable_by sort_unstable_by_key split split_inclusive
    split_once split_terminator splitn starts_with strip_prefix strip_suffix take_while then then_with
    trim_end_matches trim_matches trim_start_matches try_fold try_for_each try_with unwrap_or_else
    with with_context";
/// The ones of these that get a value when the receiver is a collection, and not a text. `split` of
/// a list gets a function too.
const OF_TEXT: &str = "contains ends_with replace starts_with strip_prefix";
/// The ones that change it.
const CHANGES_BY_NAME: &str = "as_deref_mut as_mut sort";
/// They read what they get as an iterator.
const READ_ITERATORS: &str = "chain extend flat_map flatten zip";
const NUMBERS: &str = "char f32 f64 i8 i16 i32 i64 i128 isize u8 u16 u32 u64 u128 usize";
/// The functions that make a value in memory, by their full path, with the type of the value.
const PATHS: [(&str, &str, &str); 54] = [
    ("Box", "new", ""),
    ("Default", "default", ""),
    ("String", "from from_utf8_lossy new with_capacity", "str"),
    ("Vec", "from new with_capacity", "Vec"),
    (
        "chrono::Duration",
        "days hours milliseconds minutes seconds",
        "Duration",
    ),
    (
        "chrono::TimeDelta",
        "days hours milliseconds minutes seconds",
        "Duration",
    ),
    ("chrono::Utc", "now", "DateTime"),
    ("iii_sdk::CallRequest", "new", "CallRequest"),
    ("iii_sdk::TriggerRequest", "new", "CallRequest"),
    (
        "serde_json",
        "from_slice from_str from_value to_string to_string_pretty to_value to_vec",
        "",
    ),
    ("serde_json::Map", "new with_capacity", "JsonMap"),
    ("serde::de::Error", "custom", ""),
    ("serde::ser::Error", "custom", ""),
    ("std::cell::Cell", "new", "Cell"),
    ("std::cell::RefCell", "new", "Cell"),
    ("std::cmp", "max min", ""),
    ("std::collections::BTreeMap", "from new", "Map"),
    ("std::collections::BTreeSet", "from new", "Set"),
    ("std::collections::HashMap", "from new with_capacity", "Map"),
    ("std::collections::HashSet", "from new with_capacity", "Set"),
    (
        "std::collections::VecDeque",
        "from new with_capacity",
        "Vec",
    ),
    ("std::env", "var", "Result"),
    ("std::env", "var_os", "Option"),
    ("std::io::Error", "last_os_error new other", "Error"),
    ("std::fs::OpenOptions", "new", "OpenOptions"),
    ("std::iter", "empty once repeat", "iterator"),
    ("std::net::IpAddr", "V4 V6", ""),
    ("std::path::Path", "new", "Path"),
    ("std::path::PathBuf", "from new", "Path"),
    ("std::rc::Rc", "clone new ptr_eq strong_count", ""),
    ("std::str", "from_utf8", "Result"),
    ("std::sync::Arc", "clone new ptr_eq strong_count", ""),
    ("std::sync::Mutex", "new", "Lock"),
    ("std::sync::RwLock", "new", "Lock"),
    ("std::sync::atomic::AtomicBool", "new", "Atomic"),
    ("std::sync::atomic::AtomicU64", "new", "Atomic"),
    ("std::sync::atomic::AtomicUsize", "new", "Atomic"),
    ("std::time::Instant", "now", "Instant"),
    ("std::time::SystemTime", "now", "Instant"),
    ("tokio::fs::OpenOptions", "new", "OpenOptions"),
    ("tokio::sync::Mutex", "new", "tokio Lock"),
    ("tokio::sync::Notify", "new", ""),
    ("tokio::sync::Semaphore", "new", ""),
    ("tokio::sync::broadcast", "channel", ""),
    ("tokio::sync::broadcast::Sender", "new", ""),
    ("tokio::sync::mpsc", "channel unbounded_channel", ""),
    ("tokio::sync::oneshot", "channel", ""),
    ("tokio::sync::watch", "channel", ""),
    ("tokio::sync::watch::Sender", "new", ""),
    ("tokio::sync::RwLock", "new", "tokio Lock"),
    ("tokio::time::Instant", "now", "Instant"),
    ("parking_lot::Mutex", "new", "parking_lot Lock"),
    ("parking_lot::RwLock", "new", "parking_lot Lock"),
    ("url::Url", "parse", "Result"),
];

/// The method has a name of the lists for a receiver that the scan does not know.
pub(super) fn is_by_name(name: &str) -> bool {
    let mut all = [BY_NAME, CHANGES_BY_NAME, OF_TRAITS].into_iter();
    all.any(|names| is_one_of(names, name))
}

/// A method of the lists with this name changes its value, or gives a `&mut` to it: `push`, `get_mut`.
pub(in crate::scan) fn changes(name: &str) -> bool {
    let mut lists = OF_TYPES.iter().map(|(_, _, names)| *names);
    lists.any(|names| is_one_of(names, name))
        || is_one_of(CHANGES_BY_NAME, name)
        || is_one_of(ENDS, name)
}

/// The methods of an atomic number, for a receiver that the scan does not know: with the `Ordering`
/// that they need.
fn is_of_atomic(name: &str) -> bool {
    let mut all = OF_TYPES.iter();
    let all = all.find(|(of, _, _)| *of == "Atomic");
    all.is_some_and(|(_, reads, changes)| is_one_of(reads, name) || is_one_of(changes, name))
}

fn is_one_of(all: &str, name: &str) -> bool {
    all.split_whitespace().any(|one| one == name)
}

/// The function of a library with this full path makes a value in memory: its type, or nothing.
pub(super) fn made(path: &str) -> Option<&'static str> {
    let (of, name) = path.rsplit_once("::")?;
    if is_one_of(NUMBERS, of) {
        let is_char = ["from_digit", "from_u32"].contains(&name);
        let is_known = is_char || ["from", "from_str_radix", "try_from"].contains(&name);
        return is_known.then_some(match (of, name) {
            (_, "from_str_radix" | "try_from") => "Result",
            _ if is_char => "Option",
            ("char", _) => "char",
            ("f32" | "f64", _) => "float",
            _ => "int",
        });
    }
    let mut all = PATHS.iter();
    let found = all.find(|(known, names, _)| *known == of && is_one_of(names, name))?;
    Some(found.2)
}

impl<'a> File<'_, 'a> {
    /// The method `name` of a value like `of` only reads or changes a value in memory.
    fn is_harmless(&self, of: &Shape<'a>, name: &str) -> bool {
        let known = match of {
            Shape::Own((_, item)) => {
                return is_one_of(OF_TRAITS, name) && self.scanner.method_of(*item, name).is_none();
            }
            Shape::Unknown => {
                return self.scanner.methods_named(name).is_empty() && is_by_name(name);
            }
            Shape::Of(known, _) => *known,
        };
        // `impl Rows for Vec<Row>` of the worker, with the same name.
        if self.scanner.extends_a_library(name) {
            return false;
        }
        if is_by_name(name) {
            return true;
        }
        let has = |names: &str| is_one_of(names, name);
        let mut all = OF_TYPES.iter();
        if all.any(|(of, reads, changes)| *of == known && (has(reads) || has(changes))) {
            return true;
        }
        let holds = [
            "Cell", "JsonMap", "Map", "Option", "Set", "Value", "Vec", "iterator",
        ];
        let ends = holds.contains(&known) && is_one_of(ENDS, name);
        ends && self.is_plain(of, 0)
    }

    /// No part of the value has a `Drop`: it is of texts, numbers and types of the worker with such
    /// fields.
    fn is_plain(&self, of: &Shape<'a>, depth: usize) -> bool {
        const PLAIN: [&str; 17] = [
            "()",
            "Atomic",
            "DateTime",
            "Duration",
            "Instant",
            "JsonMap",
            "Metadata",
            "Number",
            "OpenOptions",
            "Ordering",
            "OsStr",
            "Path",
            "Url",
            "Value",
            "bool",
            "char",
            "str",
        ];
        const HOLD: [&str; 10] = [
            "Cell",
            "Lock",
            "Map",
            "Option",
            "Result",
            "Set",
            "Vec",
            "parking_lot Lock",
            "tokio Lock",
            "tuple",
        ];
        match of {
            Shape::Of("float" | "int", _) => true,
            Shape::Of(name, _) if PLAIN.contains(name) => true,
            Shape::Of(name, given) if HOLD.contains(name) => {
                !given.is_empty() && given.iter().all(|one| self.is_plain(one, depth))
            }
            Shape::Of(..) => false,
            Shape::Own((_, item)) if self.scanner.has_drop(&text(item.field("name"))) => false,
            Shape::Own(_) if depth < 4 => {
                let each = self.types_in(of);
                each.iter().all(|one| self.is_plain(one, depth + 1))
            }
            _ => false,
        }
    }

    /// The call of a method only makes a value.
    pub(super) fn is_value_call(&self, node: N<'a>, method: &str) -> bool {
        let of = node.field("function").map(without_types);
        let of = of.and_then(|of| of.field("value"));
        let shape = of.map_or(Shape::Unknown, |of| self.shape(of));
        let given = node.field("arguments").map(N::named).unwrap_or_default();
        if matches!(shape, Shape::Unknown) && is_of_atomic(method) {
            let is_order = |n: &N| last_part(&n.text(), "Ordering::") != n.text();
            return given.last().is_some_and(is_order)
                && self.scanner.methods_named(method).is_empty();
        }
        if method == "serialize" {
            return self.is_of_serde(node);
        }
        // `store.lock()`. What `client.lock().await` does is not known.
        if matches!(shape, Shape::Unknown) && method == "lock" {
            let waits = node.parent().is_some_and(|up| up.is(&["await_expression"]));
            return given.is_empty() && !waits && self.scanner.methods_named(method).is_empty();
        }
        if !self.is_harmless(&shape, method) {
            return false;
        }
        !is_one_of(READ_ITERATORS, method) || {
            let each = given.iter().filter(|n| !n.is(NO_CODE));
            let mut each = each.map(|given| match given.is(&["closure_expression"]) {
                true => self.result_of(*given, Shape::Unknown),
                false => self.shape(*given),
            });
            each.all(|of| element(&of).is_some())
                && (method != "flatten" || element(&shape.given(0)).is_some())
        }
    }

    /// `Value::deserialize(deserializer)` in an `impl Deserialize`, with the parameter: the code that
    /// made it is the one that reads.
    pub(super) fn is_of_serde(&self, node: N<'a>) -> bool {
        let name = |of: Option<N>| text(of).trim_start_matches("&mut ").to_string();
        let function = enclosing_item(node).filter(|n| n.is(&["function_item"]));
        let given = node.field("arguments").map(N::named).unwrap_or_default();
        let of_trait = function.filter(|of| {
            ["deserialize", "serialize"].contains(&text(of.field("name")).as_str())
                && of
                    .parent()
                    .and_then(N::parent)
                    .is_some_and(|up| up.field("trait").is_some())
        });
        let all = of_trait.and_then(|of| of.field("parameters")).map(N::named);
        let mut all = all
            .into_iter()
            .flatten()
            .map(|one| name(one.field("pattern")));
        given.len() == 1 && all.any(|one| one == name(given.first().copied()))
    }

    /// The method of the call in the tokens `all` of a macro, whose name is the token `at`.
    pub(super) fn is_value_token(&self, all: &[N<'a>], at: usize) -> bool {
        let Some(of) = at.checked_sub(2) else {
            return false;
        };
        let name = all[at].text();
        let shape = self.shape_of_tokens(all, of);
        if !self.is_harmless(&shape, &name) || is_one_of(READ_ITERATORS, &name) {
            return false;
        }
        // `.map(save)`: only a closure, or a text.
        let given = all[at + 1..].iter().find(|n| n.is(&["token_tree"]));
        let first = given.and_then(|list| {
            list.named()
                .first()
                .copied()
                .zip(list.children().get(1).copied())
        });
        !is_one_of(RUN_CODE, &name)
            || first.is_some_and(|(named, first)| {
                ["|", "||", "move"].contains(&first.text().as_str())
                    || named.same(first) && first.is(&["char_literal", "string_literal"])
            })
    }

    /// The function of the worker behind the call in the tokens of a macro: `self.shown()`.
    pub(super) fn own_of_token(&self, all: &[N<'a>], at: usize) -> Vec<(String, usize, usize)> {
        let of = at.checked_sub(2).map(|of| self.shape_of_tokens(all, of));
        let Some(Shape::Own((_, item))) = of else {
            return vec![];
        };
        let method = all[at].text();
        let found = match self.scanner.extends_each_type(&method) {
            true => None,
            false => self.scanner.method_of(item, &method),
        };
        found.map(|at| self.owned(at).lines).into_iter().collect()
    }

    /// The function with this path makes a value: `Vec::new`, in the tokens of a macro.
    pub(super) fn is_value_path(&self, name: &str) -> bool {
        !self.is_own_start(name) && self.full(name).is_some_and(|path| made(&path).is_some())
    }

    /// `Vec` of `Vec::new` is a type of the worker, or `max` of `max(a, b)` a function of it.
    fn is_own_start(&self, path: &str) -> bool {
        let (first, is_path) = match path.split_once("::") {
            Some((first, _)) => (first, true),
            None => (path, false),
        };
        !self.uses.0.contains_key(first)
            && match is_path {
                true => self.scanner.has_type(first),
                false => self.own.has(first),
            }
    }

    /// The code that the method runs with what it gets: a closure of the line, or a function.
    pub(super) fn code_given(&mut self, node: N<'a>, method: &str) {
        let of = node.field("function").map(without_types);
        let of = of.and_then(|of| of.field("value"));
        let is_lock = method == "unwrap_or_else" && of.is_some_and(is_lock);
        let of = of.map_or("", |of| self.shape(of).name());
        let is_value = ["Cell", "JsonMap", "Map", "Path", "Set", "Vec"].contains(&of);
        if !is_one_of(RUN_CODE, method) || is_value && is_one_of(OF_TEXT, method) {
            return;
        }
        for given in node.field("arguments").map(N::named).unwrap_or_default() {
            if !given.is(NO_CODE) && !(is_lock && self.is_of_a_panic(given)) {
                self.run_given(given);
            }
        }
    }

    /// `PoisonError::into_inner`: the value of a lock that a panic left (see [`unlocks`]).
    fn is_of_a_panic(&self, given: N<'a>) -> bool {
        given.is(&["scoped_identifier"])
            && self.full(&given.text()).as_deref() == Some("std::sync::PoisonError::into_inner")
    }

    fn run_given(&mut self, given: N<'a>) {
        let unknown = |this: &mut Self| {
            let what = one_line(given);
            this.add(given, what, false, vec![]);
        };
        match given.kind() {
            "closure_expression" => {}
            "char_literal" | "string_literal" | "raw_string_literal" | "integer_literal"
            | "boolean_literal" | "range_expression" | "unit_expression" => {}
            "reference_expression" | "parenthesized_expression" | "array_expression" => {
                let under = given.named_without(NO_CODE);
                let under = under.into_iter().filter(|n| !n.is(&["mutable_specifier"]));
                under.for_each(|one| self.run_given(one));
            }
            "scoped_identifier" => {
                let path = given.text();
                let (of, last) = path.rsplit_once("::").unwrap_or(("", &path));
                let of = last_part(of, "::");
                // A variant or a type makes a value; `?` runs the same code as `Error::from`.
                let is_constant = last.len() > 1 && !last.contains(char::is_lowercase);
                let is_trait = starts_upper(of)
                    && !self.has_inherent(of, last)
                    && (is_one_of(OF_TRAITS, last) || is_one_of(MAKERS, last));
                if starts_upper(last) && !is_constant || is_trait || self.is_method_path(of, last) {
                    return;
                }
                match self.own_rust_name(given) {
                    Does::Own(of) => self.add(given, path.clone(), false, lines_of(of)),
                    _ if self.full(&path).is_some_and(|path| made(&path).is_some()) => {}
                    _ => unknown(self),
                }
            }
            "identifier" => {
                let name = given.text();
                let is_constant = name.len() > 1 && !name.contains(char::is_lowercase);
                if starts_upper(&name) && !is_constant {
                    return;
                }
                if let Some(of) = self.scanner.closure_of(given) {
                    let of = vec![self.owned((self.at, of))];
                    return self.add(given, name, false, lines_of(of));
                }
                let shape = self.shape(given);
                if !["", "closure"].contains(&shape.name()) || matches!(shape, Shape::Own(_)) {
                    return;
                }
                match self.scanner.is_local(given) {
                    true => unknown(self),
                    false => match self.own_rust_name(given) {
                        Does::Own(of) => self.add(given, name, false, lines_of(of)),
                        _ => unknown(self),
                    },
                }
            }
            _ => {
                if ["", "closure"].contains(&self.shape(given).name()) {
                    unknown(self);
                }
            }
        }
    }

    /// `str::len`, `Option::is_some`: a method of the lists.
    fn is_method_path(&self, of: &str, name: &str) -> bool {
        let known = self.type_of_path(of);
        known.is_some_and(|known| {
            !is_one_of(RUN_CODE, name) && self.is_harmless(&Shape::of(known), name)
        })
    }

    /// The type `of` in the path of a method, as `Option` of `Option::is_some`.
    fn type_of_path(&self, of: &str) -> Option<&'static str> {
        if self.own.has(of) {
            return None;
        }
        Some(match of {
            "str" | "String" => "str",
            "Option" => "Option",
            "Result" => "Result",
            "Value" => "Value",
            "Vec" => "Vec",
            "char" => "char",
            _ if is_one_of(NUMBERS, of) => "int",
            _ => return None,
        })
    }

    /// `Page::default()`, `Error::from(e)`: a trait of `std`. An `impl` of the worker is in
    /// `Scan::implicit`.
    pub(super) fn is_trait_path(&self, name: &str) -> bool {
        let Some((of, last)) = name.rsplit_once("::") else {
            return false;
        };
        is_one_of(MAKERS, last)
            && starts_upper(last_part(of, "::"))
            && !self.has_inherent(last_part(of, "::"), last)
    }

    /// `Store::from` is a method that the worker gives to the type with no trait.
    fn has_inherent(&self, of: &str, name: &str) -> bool {
        let of = self.uses.get(of).map_or(of, |path| last_part(path, "::"));
        // `Self`, and `type Kept = Store`: in doubt, each type.
        let is_sure = of != "Self" && !self.scanner.is_alias(of);
        let mut all = self.inherent.iter().filter_map(|one| one.rsplit_once("::"));
        all.any(|(owner, method)| method == name && (owner == of || !is_sure))
    }

    /// The call opens a file: `File::open(path)`, `OpenOptions::new().read(true).open(path)`.
    pub(super) fn is_open(&self, node: N<'a>, name: &str) -> bool {
        if name == ".open" {
            let of = node.field("function").and_then(|of| of.field("value"));
            return of.is_some_and(|of| self.shape(of).name() == "OpenOptions");
        }
        let names = ["create", "create_new", "open"];
        self.full(name).is_some_and(|path| {
            let of = path.rsplit_once("::");
            of.is_some_and(|(of, name)| {
                ["std::fs::File", "tokio::fs::File"].contains(&of) && names.contains(&name)
            })
        })
    }

    /// What the macro `write!` writes to is a text or a `Formatter`.
    pub(super) fn writes_a_text(&self, node: N<'a>) -> bool {
        let list = node.named().into_iter().find(|n| n.is(&["token_tree"]));
        let all = list.map(N::children).unwrap_or_default();
        let end = all.iter().position(|n| n.text() == ",");
        let of = end.and_then(|end| end.checked_sub(1));
        of.is_some_and(|of| ["Formatter", "str"].contains(&self.shape_of_tokens(&all, of).name()))
    }

    /// The assignment ends the life of a value that is not in a variable of the function, and the
    /// value can have a `Drop`: `self.guard = None`.
    pub(super) fn ends_a_value(&self, node: N<'a>) -> bool {
        let (Some(left), Some(right)) = (node.field("left"), node.field("right")) else {
            return false;
        };
        let ends = |one: N<'a>| {
            let is_local = one.is(&["identifier"]) && self.scanner.is_local(one);
            !is_local && !self.is_plain(&self.shape(one), 0)
        };
        // `(self.most, self.until) = (1, None)`
        match left.is(&["tuple_expression"]) {
            true => left.named_without(NO_CODE).into_iter().any(ends),
            false => ends(left) && !self.says_the_old_one(right),
        }
    }

    /// The new value is plain, so the old one is too. Not for a type that can be there as a
    /// `Box<dyn Step>`: the old value can be of another type, with a `Drop`.
    fn says_the_old_one(&self, new: N<'a>) -> bool {
        const BOXES: [&str; 3] = ["Box::new", "std::rc::Rc::new", "std::sync::Arc::new"];
        let shape = self.shape(new);
        let is_box = |n: N<'a>| {
            let of = n.field("function").filter(|_| n.is(&["call_expression"]));
            let path = of.and_then(|of| self.full(&of.text()));
            path.is_some_and(|path| BOXES.contains(&path.as_str()))
        };
        self.is_plain(&shape, 0) && !shape.has_own() && !new.walk().any(is_box)
    }

    /// The parameters that the function gets by value, with an own `Drop` in them: they end there.
    pub(super) fn ended_here(&self, function: N<'a>) -> Vec<N<'a>> {
        let all = function.field("parameters").map(N::named);
        let ended = |one: &N<'a>| match one.kind() {
            "self_parameter" if !one.text().contains('&') => {
                let of = crate::lang::impl_type(function);
                of.is_some_and(|of| self.has_own_drop(&self.scanner.shape(self.at, of), 0))
            }
            // Not `Option<&Guard>`.
            "parameter" => one.field("type").is_some_and(|of| {
                let is_there = |n: &N<'a>| n.is(&["scoped_type_identifier", "type_identifier"]);
                let mut all = without_references(of).into_iter().filter(is_there);
                all.any(|of| self.has_own_drop(&self.scanner.shape(self.at, of), 0))
            }),
            _ => false,
        };
        all.into_iter().flatten().filter(ended).collect()
    }

    fn has_own_drop(&self, of: &Shape<'a>, depth: usize) -> bool {
        match of {
            Shape::Own((_, item)) if self.scanner.has_drop(&text(item.field("name"))) => true,
            Shape::Own(_) if depth < 4 => {
                let each = self.types_in(of);
                each.iter().any(|one| self.has_own_drop(one, depth + 1))
            }
            Shape::Of(_, given) => given.iter().any(|one| self.has_own_drop(one, depth)),
            _ => false,
        }
    }

    /// The types of the fields of a type of the worker.
    fn types_in(&self, of: &Shape<'a>) -> Vec<Shape<'a>> {
        let Shape::Own((file, item)) = of else {
            return vec![];
        };
        let parts = item.field("body").map(N::walk).into_iter().flatten();
        let types = parts.flat_map(|part| {
            match part.is(&["field_declaration", "ordered_field_declaration_list"]) {
                true => part.fields("type"),
                false => vec![],
            }
        });
        types.map(|of| self.scanner.shape(*file, of)).collect()
    }

    /// The loop reads a value in memory.
    pub(super) fn is_known_loop(&self, value: N<'a>) -> bool {
        element(&self.shape(value)).is_some()
    }

    /// What the scan knows of the type of an expression.
    pub(super) fn shape(&self, node: N<'a>) -> Shape<'a> {
        let id = node.node.id();
        if let Some(known) = self.shapes.borrow().get(&id) {
            return known.clone();
        }
        if self.deep.get() >= MOST_DEEP {
            return Shape::Unknown;
        }
        self.shapes.borrow_mut().insert(id, Shape::Unknown);
        self.deep.set(self.deep.get() + 1);
        let found = self.shape_now(node).unwrap_or(Shape::Unknown);
        self.deep.set(self.deep.get() - 1);
        self.shapes.borrow_mut().insert(id, found.clone());
        found
    }

    fn shape_now(&self, node: N<'a>) -> Option<Shape<'a>> {
        let under = || node.named_without(NO_CODE);
        Some(match node.kind() {
            "string_literal" | "raw_string_literal" => Shape::of("str"),
            "integer_literal" => Shape::of("int"),
            "float_literal" => Shape::of("float"),
            "char_literal" => Shape::of("char"),
            "boolean_literal" => Shape::of("bool"),
            "unit_expression" => Shape::of("()"),
            "closure_expression" => Shape::of("closure"),
            "self" => self.scanner.written_shape(self.at, node),
            "identifier" => self.shape_of_name(node)?,
            "reference_expression" => self.shape(node.field("value")?),
            "parenthesized_expression" | "unary_expression" => self.shape(*under().first()?),
            "array_expression" => {
                let mut all = under();
                if node.field("length").is_some() {
                    all.truncate(1);
                }
                let of = (!all.is_empty()).then(|| self.one_type_of(all));
                Shape::Of("Vec", of.into_iter().collect())
            }
            "tuple_expression" => Shape::Of(
                "tuple",
                under().into_iter().map(|one| self.shape(one)).collect(),
            ),
            "type_cast_expression" => self.scanner.shape(self.at, node.field("type")?),
            "binary_expression" => {
                let operator = text(node.field("operator"));
                let left = self.shape(node.field("left")?);
                match operator.as_str() {
                    "==" | "!=" | "<" | ">" | "<=" | ">=" | "&&" | "||" => Shape::of("bool"),
                    _ if ["float", "int", "str"].contains(&left.name()) => left,
                    _ => return None,
                }
            }
            "block" | "unsafe_block" => {
                let last = under().last().copied()?;
                match last.is(&["expression_statement", "let_declaration"]) {
                    true => return None,
                    false => self.shape(last),
                }
            }
            "if_expression" => {
                let other = node.field("alternative");
                let other = other.and_then(|n| n.named().last().copied());
                let each = [node.field("consequence"), other].into_iter().flatten();
                self.one_type_of(each.collect())
            }
            "match_expression" => {
                let arms = node.field("body").map(N::named).unwrap_or_default();
                let values = arms.into_iter().filter_map(|arm| arm.field("value"));
                self.one_type_of(values.collect())
            }
            "struct_expression" => Shape::Own(self.scanner.own_item(self.at, node.field("name")?)?),
            "field_expression" => self.field(
                &self.shape(node.field("value")?),
                &text(node.field("field")),
            ),
            "index_expression" => {
                let parts = under();
                let (of, at) = (self.shape(*parts.first()?), *parts.get(1)?);
                self.index(&of, at.is(&["range_expression"]))
            }
            "try_expression" => opened(&self.shape(*under().first()?)),
            "await_expression" => {
                let of = self.shape(*under().first()?);
                (of.name() == "future").then(|| of.given(0))?
            }
            "macro_invocation" => match text(node.field("macro")).as_str() {
                "format" if !self.own.has("format!") => Shape::of("str"),
                "vec" if !self.own.has("vec!") => Shape::of("Vec"),
                "json" | "serde_json::json" if !self.own.has("json!") => Shape::of("Value"),
                _ => return None,
            },
            "call_expression" => self.shape_of_call(node)?,
            _ => return None,
        })
    }

    /// The type of the branches of an `if` or a `match`, or of the values of a list. It is of all of
    /// them: a `Box<dyn Step>` in one branch takes in the `Box<Idle>` of another one. So a type of the
    /// worker counts only when each branch gives it, or gives no value.
    fn one_type_of(&self, all: Vec<N<'a>>) -> Shape<'a> {
        let all = all.into_iter().filter(|one| !self.leaves(*one));
        let (none_yet, all): (Vec<N<'a>>, Vec<N<'a>>) =
            all.map(end_of).partition(|one| self.is_none_yet(*one));
        // `(rows, None)` and `(vec![], Some(n))`: each place by itself.
        let places = all
            .first()
            .map_or(0, |one| one.named_without(NO_CODE).len());
        let is_tuple = |one: &N<'a>| {
            one.is(&["tuple_expression"]) && one.named_without(NO_CODE).len() == places
        };
        if !all.is_empty() && all.iter().all(is_tuple) {
            let rows: Vec<Vec<N<'a>>> = all.iter().map(|one| one.named_without(NO_CODE)).collect();
            let each = (0..places).map(|at| rows.iter().map(|row| row[at]).collect());
            return Shape::Of("tuple", each.map(|all| self.one_type_of(all)).collect());
        }
        let all: Vec<Shape<'a>> = all.into_iter().map(|one| self.shape(one)).collect();
        // `Vec::new()` is a `Vec`, also when nothing says of what.
        let mut none_yet = none_yet.into_iter().map(|one| self.shape(one));
        let first = agreed(&all).or_else(|| none_yet.next());
        first.unwrap_or(Shape::Unknown)
    }

    /// The type of what `map_or` and `map_or_else` give back: of the default `given`, and of the
    /// value of the function, as for the branches of an `if` (see [`Self::one_type_of`]).
    fn one_or_default(
        &self,
        given: Option<N<'a>>,
        default: Shape<'a>,
        other: Shape<'a>,
    ) -> Shape<'a> {
        let value = given.map(|given| given.field("body").unwrap_or(given));
        let of = match value.is_some_and(|value| self.is_none_yet(end_of(value))) {
            true => agreed(&[other]).or(Some(default)),
            false => agreed(&[default, other]),
        };
        of.unwrap_or(Shape::Unknown)
    }

    /// `None`, `Vec::new()`: the value has the type that another branch says.
    fn is_none_yet(&self, value: N<'a>) -> bool {
        let is_new = |name: &str| {
            let of = self.full(name).filter(|path| path.ends_with("::new"));
            let of = of.and_then(|path| made(&path));
            of.is_some_and(|of| ["JsonMap", "Map", "Set", "Vec"].contains(&of))
        };
        let name = value.text();
        name == "None" || name.strip_suffix("()").is_some_and(is_new)
    }

    /// The branch gives no value. A block that ends with `;` leaves when another branch gives one.
    fn leaves(&self, branch: N<'a>) -> bool {
        const LEAVE: &str = "bail panic todo unimplemented unreachable";
        match branch.kind() {
            "break_expression" | "continue_expression" | "return_expression" => true,
            "macro_invocation" => {
                let name = text(branch.field("macro"));
                is_one_of(LEAVE, last_part(&name, "::")) && !self.own.has(&format!("{name}!"))
            }
            "block" => {
                let last = branch.named_without(NO_CODE).last().copied();
                last.is_some_and(|last| last.text().ends_with(';'))
            }
            _ => false,
        }
    }

    fn field(&self, of: &Shape<'a>, name: &str) -> Shape<'a> {
        match of {
            Shape::Own(item) => self.scanner.field_shape(*item, name),
            Shape::Of("tuple", given) => {
                let at = name.parse::<usize>().ok();
                let of = at.and_then(|at| given.get(at)).cloned();
                of.unwrap_or(Shape::Unknown)
            }
            _ => Shape::Unknown,
        }
    }

    fn index(&self, of: &Shape<'a>, is_range: bool) -> Shape<'a> {
        match of.name() {
            "str" => of.clone(),
            "Vec" if is_range => of.clone(),
            "Vec" => of.given(0),
            "Map" => of.given(1),
            "JsonMap" | "Value" => Shape::of("Value"),
            _ => Shape::Unknown,
        }
    }

    /// The type of a local name, or of a constant of the worker.
    fn shape_of_name(&self, name: N<'a>) -> Option<Shape<'a>> {
        if !self.scanner.is_local(name) {
            if let Some(of) = self.task_local(name) {
                return Some(of);
            }
            let of = self
                .constants
                .get(&name.text())
                .filter(|all| all.len() == 1)?;
            let is_own = !self.uses.0.contains_key(&name.text());
            return is_own.then(|| self.scanner.shape(self.at, of[0]));
        }
        let word = name.text();
        let binding = self.scanner.surely_bound(name)?;
        let (value, pattern) = match binding {
            Binding::Parameter(parameter) => {
                let of = self.scanner.shape(self.at, parameter.field("type")?);
                return part(self, parameter.field("pattern")?, of, &word);
            }
            Binding::Unknown(all) if all.is(&["closure_parameters"]) => {
                return self.shape_of_argument(all, &word);
            }
            Binding::Unknown(parameter) if parameter.is(&["parameter"]) => {
                let of = self.scanner.shape(self.at, parameter.field("type")?);
                return part(self, parameter.field("pattern")?, of, &word);
            }
            Binding::Value(value) | Binding::Part(value) => (value, value.parent()?),
            // `Value::Array(items)`, `Page { rows, .. }`.
            Binding::Unknown(pattern) => {
                let mut up = pattern.parent()?;
                while up.is(&["match_arm", "match_block", "match_pattern"]) {
                    up = up.parent()?;
                }
                (up.field("value")?, up)
            }
        };
        let up = pattern;
        let (pattern, of) = match up.kind() {
            "let_declaration" => {
                let of = match up.field("type") {
                    Some(written) => self.scanner.shape(self.at, written),
                    None => self.shape(value),
                };
                (up.field("pattern")?, of)
            }
            "let_condition" => (up.field("pattern")?, self.shape(value)),
            "for_expression" => (up.field("pattern")?, element(&self.shape(value))?),
            "match_expression" => {
                let mut arm = name.parent()?;
                while !(arm.is(&["match_arm"])
                    && arm
                        .parent()
                        .and_then(N::parent)
                        .is_some_and(|of| of.same(up)))
                {
                    arm = arm.parent()?;
                }
                (*arm.field("pattern")?.named().first()?, self.shape(value))
            }
            _ => return None,
        };
        part(self, pattern, of, &word)
    }

    /// The `static` of a `tokio::task_local!` in the module of the name.
    fn task_local(&self, name: N<'a>) -> Option<Shape<'a>> {
        let word = name.text();
        let [(made, of)] = &self.task_locals.get(&word)?[..] else {
            return None;
        };
        let module = |of: N<'a>| {
            let mut up = of.parent();
            while let Some(at) = up.filter(|at| !at.is(&["mod_item"])) {
                up = at.parent();
            }
            up.map(N::start)
        };
        let name_of_macro = text(made.field("macro"));
        let has_value = of.iter().any(|n| n.text() == "=");
        if self.constants.contains_key(&word)
            || self.uses.0.contains_key(&word)
            || self.full(&name_of_macro)? != "tokio::task_local"
            || self.own.has("task_local!")
            || has_value
            || module(*made) != module(name)
        {
            return None;
        }
        let path = of.iter().map(|n| n.text());
        let path: String = path.take_while(|part| part != "<").collect();
        let is_cell = !self.scanner.has_type("RefCell")
            && self.full(&path).as_deref() == Some("std::cell::RefCell");
        let value = match is_cell {
            true => Shape::of("Cell"),
            false => Shape::Unknown,
        };
        Some(Shape::Of("TaskLocal", vec![value]))
    }

    /// The type of the name `word`, a parameter of a closure: `row` of `rows.iter().map(|row| ..)`.
    fn shape_of_argument(&self, all: N<'a>, word: &str) -> Option<Shape<'a>> {
        let has = |n: &N<'a>| n.walk().any(|n| n.is(&["identifier"]) && n.text() == word);
        let parameters = parts(all);
        let at = parameters.iter().position(has)?;
        let one = parameters[at];
        if one.is(&["parameter"]) {
            let of = self.scanner.shape(self.at, one.field("type")?);
            return part(self, one.field("pattern")?, of, word);
        }
        let closure = all.parent()?;
        let list = closure.parent().filter(|up| up.is(&["arguments"]))?;
        let place = list.named_without(NO_CODE);
        let place = place.iter().position(|n| n.same(closure))?;
        let call = list.parent()?;
        let of = without_types(call.field("function")?);
        let method = text(of.field("field"));
        let value = self.shape(of.field("value")?);
        if self.scanner.extends_a_library(&method) {
            return None;
        }
        let first = || value.given(0);
        let of = match (value.name(), method.as_str()) {
            ("Option", "map_or" | "map_or_else") if place == 1 => first(),
            ("Result", "map_or") if place == 1 => first(),
            ("Result", "map_or_else") => value.given(1 - place.min(1)),
            (
                "Option" | "Result",
                "and_then" | "filter" | "inspect" | "is_none_or" | "is_ok_and" | "is_some_and"
                | "map",
            ) => first(),
            ("Result", "inspect_err" | "is_err_and" | "map_err" | "or_else" | "unwrap_or_else") => {
                value.given(1)
            }
            ("iterator", "fold" | "try_fold") => match at {
                0 => self.shape(*list.named_without(NO_CODE).first()?),
                _ => first(),
            },
            // Not the state of `scan`.
            ("iterator" | "Set", name) if is_one_of(RUN_CODE, name) => first(),
            (
                "Vec",
                "retain"
                | "sort_by"
                | "sort_by_cached_key"
                | "sort_by_key"
                | "sort_unstable_by"
                | "sort_unstable_by_key"
                | "binary_search_by"
                | "binary_search_by_key"
                | "dedup_by_key",
            ) => first(),
            ("Map" | "JsonMap", "retain") => value.given(at),
            ("Entry", "and_modify") => value.given(1),
            ("TaskLocal", "try_with" | "with") => first(),
            ("str", name) if is_one_of(RUN_CODE, name) => Shape::of("char"),
            _ => return None,
        };
        part(self, one, of, word)
    }

    /// The type of what the closure gives back, or the function `String::from`.
    /// `input`: the value that it gets.
    fn result_of(&self, code: N<'a>, input: Shape<'a>) -> Shape<'a> {
        match code.kind() {
            "closure_expression" => match code.field("return_type") {
                Some(written) => self.scanner.shape(self.at, written),
                None => {
                    let body = code.field("body");
                    let of = body.map_or(Shape::Unknown, |body| self.shape(body));
                    let mut all = code.walk();
                    match of.has_own() && all.any(|n| n.is(&["return_expression"])) {
                        true => Shape::Unknown,
                        false => of,
                    }
                }
            },
            "scoped_identifier" => {
                let path = code.text();
                let (of, name) = path.rsplit_once("::").unwrap_or(("", &path));
                if let Some(known) = self.type_of_path(last_part(of, "::")) {
                    let input = match input.name() == known {
                        true => input,
                        false => Shape::of(known),
                    };
                    let found = self.gives(&input, name, &[], None);
                    if let Some(found) = found {
                        return found;
                    }
                }
                if let Does::Own(all) = self.own_rust_name(code) {
                    let one = self.the_one(code, &all);
                    return one
                        .and_then(|one| self.returned(one))
                        .unwrap_or(Shape::Unknown);
                }
                let path = self.full(&code.text());
                let of = path.and_then(|path| made(&path));
                of.filter(|of| !of.is_empty())
                    .map_or(Shape::Unknown, Shape::of)
            }
            _ => Shape::Unknown,
        }
    }

    fn shape_of_call(&self, node: N<'a>) -> Option<Shape<'a>> {
        let function = node.field("function")?;
        let types = function.field("type_arguments").map(N::named);
        let turbofish = types.and_then(|all| all.first().copied());
        let of = without_types(function);
        let given = node
            .field("arguments")
            .map(|all| all.named_without(NO_CODE));
        let given = given.unwrap_or_default();
        if of.is(&["field_expression"]) {
            if self.marks.contains(&node.node.id()) {
                return Some(self.shape(of.field("value")?));
            }
            let method = text(of.field("field"));
            let value = self.shape(of.field("value")?);
            if let Shape::Own((_, item)) = &value
                && !self.scanner.extends_each_type(&method)
                && let Some(found) = self.scanner.method_of(*item, &method)
            {
                return self.returned(found);
            }
            if self.scanner.extends_a_library(&method) {
                return None;
            }
            return self.gives(&value, &method, &given, turbofish);
        }
        let name = of.text();
        if self.scanner.is_local(of) {
            let closure = self.scanner.closure_of(of)?;
            let found = self.result_of(closure, Shape::Unknown);
            // `let make: fn() -> Box<dyn Step> = || Box::new(Idle::new());`
            let written = closure.parent().and_then(|up| up.field("type"));
            return (written.is_none() || !found.has_own()).then_some(found);
        }
        if let Does::Own(all) = self.own_rust_name(of) {
            return self.returned(self.the_one(of, &all)?);
        }
        let first = || given.first().map_or(Shape::Unknown, |one| self.shape(*one));
        match name.as_str() {
            _ if self.is_own_start(&name) => return None,
            "Some" => return Some(Shape::Of("Option", vec![first()])),
            "Ok" => return Some(Shape::Of("Result", vec![first(), Shape::Unknown])),
            "Err" => return Some(Shape::Of("Result", vec![Shape::Unknown, first()])),
            _ => {}
        }
        let path = self.full(&name)?;
        if DURATIONS.iter().any(|of| path.starts_with(of)) {
            return Some(Shape::of("Duration"));
        }
        Some(match path.as_str() {
            "Box::new"
            | "std::rc::Rc::clone"
            | "std::rc::Rc::new"
            | "std::sync::Arc::clone"
            | "std::sync::Arc::new"
            | "std::cmp::max"
            | "std::cmp::min" => first(),
            "std::env::var" => Shape::Of("Result", vec![Shape::of("str"), Shape::Unknown]),
            "url::Url::parse" => Shape::Of("Result", vec![Shape::of("Url"), Shape::Unknown]),
            "std::fs::read_dir" => {
                let entry = Shape::Of("Result", vec![Shape::of("DirEntry"), Shape::of("Error")]);
                Shape::Of(
                    "Result",
                    vec![Shape::Of("iterator", vec![entry]), Shape::of("Error")],
                )
            }
            "std::env::var_os" => Shape::Of("Option", vec![Shape::of("OsStr")]),
            "serde_json::to_string" | "serde_json::to_string_pretty" => {
                Shape::Of("Result", vec![Shape::of("str"), Shape::of("Error")])
            }
            "serde_json::to_value" => {
                Shape::Of("Result", vec![Shape::of("Value"), Shape::of("Error")])
            }
            "serde_json::from_slice" | "serde_json::from_str" | "serde_json::from_value" => {
                let of = turbofish.map_or(Shape::Unknown, |of| self.scanner.shape(self.at, of));
                Shape::Of("Result", vec![of, Shape::of("Error")])
            }
            path if path.ends_with("::try_from") && made(path).is_some() => {
                Shape::Of("Result", vec![Shape::of("int"), Shape::Unknown])
            }
            path => Shape::of(made(path).filter(|of| !of.is_empty())?),
        })
    }

    /// The one of these functions that is in the type or in the module of the name.
    fn the_one(&self, name: N<'a>, all: &[Owned<'a>]) -> Option<At<'a>> {
        let owner = self.owner_of(name);
        let word = name.text();
        let is_plain = !word.contains("::") && !self.uses.0.contains_key(&word);
        let around = module_of(name);
        let is_here = |(file, item): At<'a>| file == self.at && module_of(item).same(around);
        let found = all
            .iter()
            .filter(|one| self.is_in(one.at, owner.as_deref()));
        let found: Vec<At<'a>> = found.map(|one| one.at).collect();
        // A function of the same module comes before the one of a `use` with `*`.
        let here: Vec<At<'a>> = found.iter().copied().filter(|one| is_here(*one)).collect();
        match (is_plain, &here[..], &found[..]) {
            (true, [one], _) | (_, _, [one]) => Some(*one),
            _ => None,
        }
    }

    /// What a function of the worker gives back, by what the code writes.
    fn returned(&self, (file, node): At<'a>) -> Option<Shape<'a>> {
        crate::access::inert(node).then_some(())?;
        let of = match node.field("return_type") {
            Some(written) => self.scanner.shape(file, written),
            None => Shape::of("()"),
        };
        Some(match is_async(node) {
            true => Shape::Of("future", vec![of]),
            false => of,
        })
    }

    /// The type of what a method gives back.
    fn gives(
        &self,
        of: &Shape<'a>,
        method: &str,
        given: &[N<'a>],
        turbofish: Option<N<'a>>,
    ) -> Option<Shape<'a>> {
        let one = |name: &'static str, of: Shape<'a>| Shape::Of(name, vec![of]);
        let pair = |a: Shape<'a>, b: Shape<'a>| Shape::Of("tuple", vec![a, b]);
        let shape = |at: usize| {
            given
                .get(at)
                .map_or(Shape::Unknown, |code| self.shape(*code))
        };
        let (t, u) = (of.given(0), of.given(1));
        // The value goes into the closure, or its error.
        let gets = match (of.name(), method) {
            ("Result", "map_err" | "or_else" | "unwrap_or_else") => u.clone(),
            _ => t.clone(),
        };
        let result = |at: usize| {
            given
                .get(at)
                .map_or(Shape::Unknown, |code| self.result_of(*code, gets.clone()))
        };
        let (text, int, bool) = (Shape::of("str"), Shape::of("int"), Shape::of("bool"));
        let name = of.name();
        // The names that say the same for each type.
        match method {
            "as_i64" | "as_u64" if name.is_empty() => return Some(one("Option", int)),
            "saturating_add" | "saturating_mul" | "saturating_sub" | "wrapping_add"
            | "wrapping_sub"
                if name.is_empty() =>
            {
                return Some(int);
            }
            "as_f64" if name.is_empty() => return Some(one("Option", Shape::of("float"))),
            "columns_ref" => return Some(Shape::of("Vec")),
            "as_deref" | "as_deref_mut" | "as_mut" | "as_ref" | "clone" | "cloned" | "copied"
            | "to_owned" => return Some(of.clone()),
            "to_ascii_lowercase" | "to_ascii_uppercase" | "to_lowercase" | "to_string"
            | "to_string_lossy" | "to_uppercase" | "trim" | "trim_end" | "trim_end_matches"
            | "trim_matches" | "trim_start" | "trim_start_matches"
                if !["char", "int"].contains(&name) || method == "to_string" =>
            {
                return Some(text);
            }
            "chars" => return Some(one("iterator", Shape::of("char"))),
            "all" | "any" | "contains" | "contains_key" | "ends_with" | "starts_with"
                if !name.is_empty() =>
            {
                return Some(bool);
            }
            "is_err" | "is_none" | "is_none_or" | "is_ok" | "is_ok_and" | "is_some"
            | "is_some_and" => return Some(bool),
            _ if !name.is_empty() && method.starts_with("is_") => return Some(bool),
            "cmp" => return Some(Shape::of("Ordering")),
            "partial_cmp" => return Some(one("Option", Shape::of("Ordering"))),
            "len" | "count" if !name.is_empty() => return Some(int),
            "strip_prefix" | "strip_suffix" if name != "Path" => return Some(one("Option", text)),
            "split_once" | "rsplit_once" => {
                return Some(one("Option", pair(text.clone(), text)));
            }
            "split_whitespace" => return Some(one("iterator", text)),
            "context" | "with_context" if ["Option", "Result"].contains(&name) => {
                return Some(Shape::Of("Result", vec![t, Shape::of("Error")]));
            }
            _ => {}
        }
        Some(match (name, method) {
            ("str", "as_str" | "into_string" | "repeat" | "replace" | "replacen") => text,
            ("str", "as_bytes" | "into_bytes") => one("Vec", int),
            ("str", "bytes") => one("iterator", int),
            ("str", "char_indices") => one("iterator", pair(int, Shape::of("char"))),
            (
                "str",
                "lines"
                | "matches"
                | "rsplit"
                | "rsplitn"
                | "split"
                | "split_ascii_whitespace"
                | "split_inclusive"
                | "split_terminator"
                | "splitn",
            ) => one("iterator", text),
            ("str", "find" | "rfind") => one("Option", int),
            ("str", "get") => one("Option", text),
            ("str", "pop") => one("Option", Shape::of("char")),
            ("str", "split_at") => pair(text.clone(), text),
            ("str", "parse") => {
                let of = turbofish.map(|of| self.scanner.shape(self.at, of));
                Shape::Of("Result", vec![of.unwrap_or(Shape::Unknown), Shape::Unknown])
            }
            ("Vec" | "Set" | "Option", "drain" | "into_iter" | "iter" | "iter_mut") => {
                one("iterator", t)
            }
            ("Set", "difference" | "intersection" | "symmetric_difference" | "union") => {
                one("iterator", t)
            }
            ("Vec", "get" | "get_mut") if given.first()?.is(&["range_expression"]) => {
                one("Option", of.clone())
            }
            (
                "Vec" | "Set",
                "back" | "first" | "first_mut" | "front" | "get" | "get_mut" | "last" | "last_mut"
                | "pop" | "pop_back" | "pop_front" | "take",
            ) => one("Option", t),
            ("Vec", "remove") => t,
            ("Vec", "as_slice" | "as_mut_slice" | "to_vec") => of.clone(),
            (
                "Vec",
                "chunks" | "chunks_exact" | "rsplit" | "rsplitn" | "split" | "split_inclusive"
                | "splitn" | "windows",
            ) => one("iterator", of.clone()),
            ("Vec", "concat" | "join") if t.name() == "str" => text,
            ("Vec", "split_first" | "split_last") => one("Option", pair(t, of.clone())),
            ("Vec", "binary_search" | "binary_search_by" | "binary_search_by_key") => {
                Shape::Of("Result", vec![int.clone(), int])
            }
            ("Option", "map") => one("Option", result(0)),
            ("Option", "and_then") => result(0),
            ("Option", "filter" | "inspect" | "or" | "or_else" | "take" | "replace" | "xor") => {
                of.clone()
            }
            ("Option", "flatten") => t,
            ("Option", "ok_or") => Shape::Of("Result", vec![t, shape(0)]),
            ("Option", "ok_or_else") => Shape::Of("Result", vec![t, result(0)]),
            ("Option", "zip") => one("Option", pair(t, shape(0).given(0))),
            ("Option" | "Result", "map_or") => {
                self.one_or_default(given.first().copied(), shape(0), result(1))
            }
            ("Option" | "Result", "map_or_else") => {
                // `u`: the error, which the first function gets.
                let first = given.first().copied();
                let default = first.map(|code| self.result_of(code, u));
                self.one_or_default(first, default.unwrap_or(Shape::Unknown), result(1))
            }
            (
                "Option" | "Result",
                "expect" | "get_or_insert" | "get_or_insert_with" | "unwrap" | "unwrap_or"
                | "unwrap_or_default" | "unwrap_or_else",
            ) => t,
            ("Result", "map") => Shape::Of("Result", vec![result(0), u]),
            ("Result", "map_err") => Shape::Of("Result", vec![t, result(0)]),
            ("Result", "and_then" | "or_else") => result(0),
            ("Result", "ok") => one("Option", t),
            ("Result", "err") => one("Option", u),
            ("Result", "expect_err" | "unwrap_err") => u,
            ("Result", "inspect" | "inspect_err") => of.clone(),
            ("iterator", "map") => one("iterator", result(0)),
            ("iterator", "filter_map" | "flat_map" | "map_while") => {
                one("iterator", element(&result(0)).unwrap_or(Shape::Unknown))
            }
            ("iterator", "flatten") => one("iterator", element(&t).unwrap_or(Shape::Unknown)),
            ("iterator", "enumerate") => one("iterator", pair(int, t)),
            ("iterator", "zip") => one(
                "iterator",
                pair(t, element(&shape(0)).unwrap_or(Shape::Unknown)),
            ),
            (
                "iterator",
                "by_ref" | "chain" | "cycle" | "filter" | "fuse" | "inspect" | "peekable" | "rev"
                | "skip" | "skip_while" | "step_by" | "take" | "take_while",
            ) => of.clone(),
            (
                "iterator",
                "find" | "last" | "max" | "max_by" | "max_by_key" | "min" | "min_by" | "min_by_key"
                | "next" | "next_back" | "nth" | "peek" | "reduce" | "rfind",
            ) => one("Option", t),
            ("iterator", "find_map") => result(0),
            ("iterator", "position" | "rposition") => one("Option", int),
            ("iterator", "fold") => shape(0),
            ("iterator", "sum" | "product") if t.name() == "int" => int,
            ("iterator", "collect") => self.scanner.shape(self.at, turbofish?),
            ("Map", "get" | "get_mut" | "insert" | "remove") => one("Option", u),
            ("Map", "into_iter" | "iter" | "iter_mut" | "range") => one("iterator", pair(t, u)),
            ("Map", "into_keys" | "keys") => one("iterator", t),
            ("Map", "into_values" | "values" | "values_mut") => one("iterator", u),
            ("Map", "first_key_value" | "last_key_value" | "pop_first" | "pop_last") => {
                one("Option", pair(t, u))
            }
            ("Map", "entry") => Shape::Of("Entry", vec![t, u]),
            ("Entry", "or_default" | "or_insert" | "or_insert_with" | "or_insert_with_key") => u,
            ("Entry", "and_modify") => of.clone(),
            ("JsonMap", "into_iter" | "iter" | "iter_mut") => {
                one("iterator", pair(text, Shape::of("Value")))
            }
            ("JsonMap", "keys") => one("iterator", text),
            ("JsonMap", "values" | "values_mut" | "into_values") => {
                one("iterator", Shape::of("Value"))
            }
            (
                "JsonMap" | "Value",
                "get" | "get_mut" | "insert" | "pointer" | "pointer_mut" | "remove",
            ) => one("Option", Shape::of("Value")),
            ("Value", "as_str") => one("Option", text),
            ("Value" | "Number", "as_i64" | "as_u64") => one("Option", int),
            ("Value" | "Number", "as_f64") => one("Option", Shape::of("float")),
            ("Value", "as_bool") => one("Option", bool),
            ("Value", "as_number") => one("Option", Shape::of("Number")),
            ("Value", "as_array" | "as_array_mut") => one("Option", one("Vec", Shape::of("Value"))),
            ("Value", "as_object" | "as_object_mut") => one("Option", Shape::of("JsonMap")),
            ("Value", "take") => of.clone(),
            ("bool", "then") => one("Option", result(0)),
            ("bool", "then_some") => one("Option", shape(0)),
            ("int", "checked_add" | "checked_div" | "checked_mul" | "checked_sub") => {
                one("Option", int)
            }
            (
                "float" | "int",
                "abs" | "abs_diff" | "clamp" | "max" | "min" | "pow" | "saturating_add"
                | "saturating_mul" | "saturating_sub" | "wrapping_add" | "wrapping_mul"
                | "wrapping_sub",
            ) => of.clone(),
            ("Duration", "as_millis" | "as_secs" | "as_micros" | "as_nanos") => int,
            ("Instant", "elapsed") => Shape::of("Duration"),
            ("Atomic", "load") => int,
            ("CallRequest", "action" | "dispatch" | "metadata" | "namespace" | "timeout") => {
                of.clone()
            }
            (
                "OpenOptions",
                "append" | "create" | "create_new" | "custom_flags" | "mode" | "read" | "truncate"
                | "write",
            ) => of.clone(),
            ("Url", "query_pairs") => one("iterator", pair(text.clone(), text)),
            ("Path", "ancestors" | "components" | "iter") => Shape::of("iterator"),
            ("DirEntry", "file_name") => Shape::of("OsStr"),
            ("DirEntry", "metadata") => {
                Shape::Of("Result", vec![Shape::of("Metadata"), Shape::of("Error")])
            }
            ("DirEntry", "path") => Shape::of("Path"),
            ("Path", "file_name" | "file_stem" | "extension") => one("Option", Shape::of("OsStr")),
            ("Path", "parent") => one("Option", Shape::of("Path")),
            ("Path" | "OsStr", "to_str") => one("Option", text),
            ("Path", "join" | "to_path_buf" | "with_extension" | "with_file_name") => {
                Shape::of("Path")
            }
            ("Cell", "borrow" | "borrow_mut" | "get" | "get_mut" | "into_inner") => t,
            ("Lock", "lock" | "read" | "write") => Shape::Of("Result", vec![t.clone(), t]),
            ("parking_lot Lock", "lock" | "read" | "write") => t,
            ("tokio Lock", "lock" | "read" | "write") => one("future", t),
            (
                "Formatter",
                "debug_list"
                | "debug_map"
                | "debug_struct"
                | "debug_tuple"
                | "entries"
                | "entry"
                | "field"
                | "finish_non_exhaustive",
            ) => of.clone(),
            _ => return None,
        })
    }

    /// The type of the value that ends with the token `at` of a macro: `self.rows.first()`.
    fn shape_of_tokens(&self, all: &[N<'a>], at: usize) -> Shape<'a> {
        let word = |at: Option<usize>| at.and_then(|at| all.get(at)).map(|n| n.text());
        let is = |at: Option<usize>, text: &str| word(at).as_deref() == Some(text);
        let token = all[at];
        let before = at.checked_sub(1);
        let after_dot = is(before, ".");
        let owner = || at.checked_sub(2).map(|at| self.shape_of_tokens(all, at));
        match token.kind() {
            "string_literal" if !after_dot => Shape::of("str"),
            "identifier" | "integer_literal" if after_dot => {
                owner().map_or(Shape::Unknown, |of| self.field(&of, &token.text()))
            }
            "identifier" if !is(before, "::") => self.shape(token),
            "self" => self.shape(token),
            "token_tree" => {
                let is_method = is(at.checked_sub(2), ".")
                    && before.is_some_and(|name| all[name].is(&["identifier"]));
                let Some(of) = at.checked_sub(3).filter(|_| is_method) else {
                    return Shape::Unknown;
                };
                let method = word(before).unwrap_or_default();
                if self.scanner.extends_a_library(&method) {
                    return Shape::Unknown;
                }
                let of = self.shape_of_tokens(all, of);
                if let Shape::Own((_, item)) = &of
                    && let Some(found) = self.scanner.method_of(*item, &method)
                {
                    return self.returned(found).unwrap_or(Shape::Unknown);
                }
                self.gives(&of, &method, &[], None)
                    .unwrap_or(Shape::Unknown)
            }
            _ => Shape::Unknown,
        }
    }
}

/// `static NAME: Type;` in the tokens of a macro: the name, and the tokens of the type.
pub(super) fn statics_in(node: N) -> Vec<(String, Vec<N>)> {
    let list = node.named().into_iter().find(|n| n.is(&["token_tree"]));
    let list = list.filter(|_| node.is(&["macro_invocation"]));
    let all = list.map(N::children).unwrap_or_default();
    let each = all.split(|n| n.text() == ";");
    let each = each.filter_map(|tokens| {
        let at = tokens.iter().position(|n| n.text() == "static")?;
        let [name, colon, of @ ..] = &tokens[at + 1..] else {
            return None;
        };
        (colon.text() == ":").then(|| (name.text(), of.to_vec()))
    });
    each.collect()
}

/// The value of a block is the one of its end.
fn end_of(node: N) -> N {
    let last = node.named_without(NO_CODE).last().copied();
    let is_end = node.is(&["block", "parenthesized_expression"]);
    match last.filter(|last| is_end && !last.is(&["expression_statement", "let_declaration"])) {
        Some(last) => end_of(last),
        None => node,
    }
}

/// The type that each of `all` has. The first known one, when it has no type of the worker in it.
fn agreed<'a>(all: &[Shape<'a>]) -> Option<Shape<'a>> {
    let is_known = |one: &&Shape<'a>| !matches!(one, Shape::Unknown);
    let first = all.iter().find(is_known);
    let first = first.filter(|of| !of.has_own() || all.iter().all(|one| one.is_same(of)));
    first.cloned()
}

/// The nodes of a written type that are behind no `&`, and not in the type of a function.
fn without_references(of: N) -> Vec<N> {
    if of.is(&["function_type", "reference_type"]) {
        return vec![];
    }
    let under = of.named().into_iter().flat_map(without_references);
    std::iter::once(of).chain(under).collect()
}

/// The elements of a list, with each `_`, which is no named node.
fn parts(list: N) -> Vec<N> {
    let marks = ["(", ")", ",", "|", "block_comment", "line_comment"];
    let all = list.children().into_iter();
    all.filter(|n| !n.is(&marks)).collect()
}

/// What `?` gives.
fn opened<'a>(of: &Shape<'a>) -> Shape<'a> {
    match ["Option", "Result"].contains(&of.name()) {
        true => of.given(0),
        false => Shape::Unknown,
    }
}

/// What a loop over the value reads. `None`: it is no value in memory.
fn element<'a>(of: &Shape<'a>) -> Option<Shape<'a>> {
    match of.name() {
        "Option" | "Result" | "Set" | "Vec" | "iterator" => Some(of.given(0)),
        "Map" => Some(Shape::Of("tuple", vec![of.given(0), of.given(1)])),
        "JsonMap" => Some(Shape::Of(
            "tuple",
            vec![Shape::of("str"), Shape::of("Value")],
        )),
        _ => None,
    }
}

/// The variant that `Page::More` names, of an `enum` with no type parameter.
fn variant_of<'a>(item: N<'a>, name: &str) -> Option<N<'a>> {
    let last = last_part(name, "::");
    let all = item
        .field("body")
        .filter(|_| item.field("type_parameters").is_none())?;
    let named = |n: &N| text(n.field("name")) == last;
    let mut all = all.named().into_iter().filter(named);
    let one = all.next().filter(|_| all.next().is_none())?;
    (!has_cfg(one)).then_some(one)
}

/// The type of the name `word` in the pattern, when the whole value is `of`.
fn part<'a>(file: &File<'_, 'a>, pattern: N<'a>, of: Shape<'a>, word: &str) -> Option<Shape<'a>> {
    let has = |n: &N<'a>| {
        n.walk()
            .any(|n| n.is(&["identifier", "shorthand_field_identifier"]) && n.text() == word)
    };
    let under = || pattern.named_without(NO_CODE);
    match pattern.kind() {
        "identifier" => Some(of),
        "mut_pattern" | "ref_pattern" | "reference_pattern" => {
            let inner = under().into_iter().find(has)?;
            part(file, inner, of, word)
        }
        "tuple_pattern" => {
            let all = parts(pattern);
            if all.iter().any(|one| one.is(&["remaining_field_pattern"])) {
                return None;
            }
            let at = all.iter().position(has)?;
            (of.name() == "tuple").then_some(())?;
            part(file, all[at], of.given(at), word)
        }
        "tuple_struct_pattern" => {
            let variant = pattern.field("type")?;
            let name = text(Some(variant));
            let all: Vec<N> = parts(pattern)
                .into_iter()
                .filter(|n| !n.same(variant))
                .collect();
            if all.iter().any(|one| one.is(&["remaining_field_pattern"])) {
                return None;
            }
            let at = all.iter().position(has)?;
            let of = match (of, name.as_str()) {
                (Shape::Of("Option", given), "Some") => given.first().cloned()?,
                (Shape::Of("Result", given), "Ok") => given.first().cloned()?,
                (Shape::Of("Result", given), "Err") => given.get(1).cloned()?,
                (Shape::Of("Value", _), name) => match last_part(name, "::") {
                    "Array" => Shape::Of("Vec", vec![Shape::of("Value")]),
                    "Bool" => Shape::of("bool"),
                    "Number" => Shape::of("Number"),
                    "Object" => Shape::of("JsonMap"),
                    "String" => Shape::of("str"),
                    _ => return None,
                },
                (Shape::Own((to, item)), name) if item.is(&["enum_item"]) => {
                    let types = variant_of(item, name)?.field("body")?.fields("type");
                    file.scanner.shape(to, *types.get(at)?)
                }
                _ => return None,
            };
            part(file, all[at], of, word)
        }
        "struct_pattern" => {
            let Shape::Own((to, item)) = of else {
                return None;
            };
            let field = under()
                .into_iter()
                .find(|n| n.is(&["field_pattern"]) && has(n))?;
            let name = text(field.field("name"));
            let of = match item.is(&["enum_item"]) {
                // `Page::More { rows }`
                true => {
                    let variant = text(pattern.field("type"));
                    let of = variant_of(item, &variant)?.field("body")?;
                    let named = |field: &N| text(field.field("name")) == name;
                    let one = of.named().into_iter().find(named)?;
                    file.scanner.shape(to, one.field("type")?)
                }
                false => file.scanner.field_shape((to, item), &name),
            };
            match field.field("pattern") {
                Some(pattern) => part(file, pattern, of, word),
                None => Some(of),
            }
        }
        _ => None,
    }
}

/// `save` of `save::<Note>`.
fn without_types(of: N) -> N {
    match of.is(&["generic_function"]) {
        true => of.field("function").unwrap_or(of),
        false => of,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_method_that_changes_its_value_has_the_mark() {
        const KNOWN: &str = "
            and_modify append as_mut borrow_mut clear dedup drain entry extend extend_from_slice
            fetch_add get_mut get_or_insert get_or_insert_with insert insert_str iter_mut
            make_ascii_lowercase next or_default or_insert or_insert_with pop pop_back pop_front push
            push_back push_front push_str remove replace reserve retain reverse set set_extension
            set_file_name sort sort_by sort_by_key sort_unstable sort_unstable_by split_off store swap
            swap_remove take truncate values_mut";
        let is_read = |name: &str| {
            let mut all = OF_TYPES.iter().map(|(_, reads, _)| *reads);
            all.any(|names| is_one_of(names, name)) || is_by_name(name)
        };
        for name in KNOWN.split_whitespace() {
            assert!(changes(name) || !is_read(name), "{name}");
        }
        for name in [
            "as_str",
            "clone",
            "get",
            "is_empty",
            "len",
            "map",
            "to_string",
        ] {
            assert!(!changes(name) && is_read(name), "{name}");
        }
    }
}
