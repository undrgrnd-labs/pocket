// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
#![allow(clippy::uninlined_format_args)]

use std::{
    cell::Cell,
    collections::HashSet,
    io::{stderr, stdout, IsTerminal, Write},
    ops::Deref,
    process::exit,
    string::String,
};

use llrt_json::stringify::json_stringify;
use llrt_numbers::float_to_string;
use llrt_utils::{
    class::{get_class_name, CUSTOM_INSPECT_SYMBOL_DESCRIPTION},
    error::ErrorExtensions,
    hash,
    primordials::{BasePrimordials, Primordial},
};
use rquickjs::{
    atom::PredefinedAtom,
    function::This,
    object::Filter,
    prelude::Rest,
    promise::PromiseState,
    runtime::JobError,
    CaughtError, Coerced, Ctx,
    Error::{self},
    Function, Object, Result, Symbol, Type, Value,
};

pub const NEWLINE: char = '\n';
pub const CARRIAGE_RETURN: char = '\r';
const SPACING: char = ' ';
const CIRCULAR: &str = "[Circular]";
pub const TIME_FORMAT: &str = "%Y-%m-%dT%H:%M:%S%.3fZ";

const MAX_EXPANSION_DEPTH: usize = 3;
const MAX_ARRAY_LENGTH: usize = 100;
const BREAK_LENGTH: usize = 80;
const COMPACT: usize = 3;

macro_rules! ascii_colors {
    ( $( $name:ident => $value:expr ),* ) => {
        #[derive(Debug, Clone, Copy)]
        pub enum Color {
            $(
                $name,
            )*
        }

        impl AsRef<str> for Color {
            fn as_ref(&self) -> &str {
                match self {
                    $(
                        Color::$name => concat!("\x1b[", stringify!($value), "m"),
                    )*
                }
            }
        }
    }
}

impl Color {
    #[inline(always)]
    fn push(self, value: &mut String) {
        value.push_str(self.as_ref())
    }

    #[inline(always)]
    fn reset(value: &mut String) {
        value.push_str(Color::RESET.as_ref())
    }
}

// Define the colors
ascii_colors!(
    RESET => 0,
    BOLD => 1,
    BLACK => 30,
    RED => 31,
    GREEN => 32,
    YELLOW => 33,
    BLUE => 34,
    MAGENTA => 35,
    CYAN => 36,
    WHITE => 37
);

#[derive(Clone)]
pub enum LogLevel {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warn = 4,
    Error = 8,
    Fatal = 16,
}

trait PushByte {
    fn push_byte(&mut self, byte: u8);
}

impl PushByte for String {
    fn push_byte(&mut self, byte: u8) {
        unsafe { self.as_mut_vec() }.push(byte);
    }
}

impl LogLevel {
    #[allow(clippy::inherent_to_string)]
    #[allow(dead_code)]
    pub fn to_string(&self) -> String {
        match self {
            LogLevel::Trace => String::from("TRACE"),
            LogLevel::Debug => String::from("DEBUG"),
            LogLevel::Info => String::from("INFO"),
            LogLevel::Warn => String::from("WARN"),
            LogLevel::Error => String::from("ERROR"),
            LogLevel::Fatal => String::from("FATAL"),
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "TRACE" => LogLevel::Trace,
            "DEBUG" => LogLevel::Debug,
            "INFO" => LogLevel::Info,
            "WARN" => LogLevel::Warn,
            "ERROR" => LogLevel::Error,
            "FATAL" => LogLevel::Fatal,
            _ => LogLevel::Info,
        }
    }
}

pub struct FormatOptions<'js> {
    color: bool,
    newline: bool,
    get_own_property_desc_fn: Function<'js>,
    object_prototype: Object<'js>,
    number_function: Function<'js>,
    parse_float: Function<'js>,
    parse_int: Function<'js>,
    object_filter: Filter,
    custom_inspect_symbol: Symbol<'js>,
    current_depth: Cell<usize>,
}

impl<'js> FormatOptions<'js> {
    pub fn new(ctx: &Ctx<'js>, color: bool, newline: bool) -> Result<Self> {
        let primordials = BasePrimordials::get(ctx)?;

        let get_own_property_desc_fn = primordials.function_get_own_property_descriptor.clone();
        let object_prototype = primordials.prototype_object.clone();

        let parse_float = primordials.function_parse_float.clone();
        let parse_int = primordials.function_parse_int.clone();

        let object_filter = Filter::new().private().string().symbol();

        let custom_inspect_symbol =
            Symbol::new_global(ctx.clone(), CUSTOM_INSPECT_SYMBOL_DESCRIPTION)?;
        let number_function = primordials.constructor_number.deref().clone();

        let options = FormatOptions {
            color,
            newline,
            object_filter,
            get_own_property_desc_fn,
            object_prototype,
            number_function,
            parse_float,
            parse_int,
            custom_inspect_symbol,
            current_depth: Cell::new(0),
        };
        Ok(options)
    }
}

pub fn format_plain<'js>(ctx: Ctx<'js>, newline: bool, args: Rest<Value<'js>>) -> Result<String> {
    format_values(&ctx, args, false, newline)
}

pub fn format<'js>(ctx: &Ctx<'js>, newline: bool, args: Rest<Value<'js>>) -> Result<String> {
    format_values(ctx, args, stdout().is_terminal(), newline)
}

pub fn format_values<'js>(
    ctx: &Ctx<'js>,
    args: Rest<Value<'js>>,
    tty: bool,
    newline: bool,
) -> Result<String> {
    let mut result = String::with_capacity(64);
    let mut options = FormatOptions::new(ctx, tty, newline)?;
    build_formatted_string(&mut result, ctx, args, &mut options)?;
    Ok(result)
}

pub fn build_formatted_string<'js>(
    result: &mut String,
    ctx: &Ctx<'js>,
    args: Rest<Value<'js>>,
    options: &mut FormatOptions<'js>,
) -> Result<()> {
    let size = args.len();
    let mut iter = args.0.into_iter().enumerate().peekable();

    let current_filter = options.object_filter;
    let default_filter = Filter::default();

    while let Some((index, arg)) = iter.next() {
        if index == 0 && size > 1 {
            if let Some(str) = arg.as_string() {
                let str = str.to_string()?;

                //fast check for format any strings
                if str.find('%').is_none() {
                    format_raw_string(result, str, options);
                    continue;
                }
                let bytes = str.as_bytes();
                let mut i = 0;
                let len = bytes.len();
                let mut next_byte;
                let mut byte;
                while i < len {
                    byte = bytes[i];
                    if byte == b'%' && i + 1 < len {
                        next_byte = bytes[i + 1];
                        i += 1;
                        if iter.peek().is_some() {
                            i += 1;

                            let mut next_value = || unsafe { iter.next().unwrap_unchecked() }.1;

                            let value = match next_byte {
                                b's' => {
                                    let value = next_value();
                                    if !(value.is_object() || value.is_big_int()) {
                                        let str = value.get::<Coerced<String>>()?;
                                        result.push_str(str.as_str());
                                        continue;
                                    }
                                    value
                                },
                                b'd' => options.number_function.call((next_value(),))?,
                                b'i' => options.parse_int.call((next_value(),))?,
                                b'f' => options.parse_float.call((next_value(),))?,
                                b'j' => {
                                    result.push_str(
                                        &json_stringify(ctx, next_value())?
                                            .unwrap_or("undefined".into()),
                                    );
                                    continue;
                                },
                                b'O' => {
                                    options.object_filter = default_filter;
                                    next_value()
                                },
                                b'o' => next_value(),
                                b'c' => {
                                    // CSS is ignored
                                    let _ = next_value();
                                    continue;
                                },
                                b'%' => {
                                    result.push_byte(byte);
                                    continue;
                                },
                                _ => {
                                    result.push_byte(byte);
                                    result.push_byte(next_byte);
                                    continue;
                                },
                            };
                            options.color = false;

                            format_raw(result, value, options)?;
                            options.object_filter = current_filter;
                            continue;
                        }
                        if next_byte != b'%' {
                            result.push_byte(byte);
                        }
                        result.push_byte(next_byte);
                    } else {
                        result.push_byte(byte);
                    }

                    i += 1;
                }
                continue;
            }
        }
        if index != 0 {
            result.push(SPACING);
        }
        format_raw(result, arg, options)?;
    }

    Ok(())
}

#[inline(always)]
fn format_raw<'js>(
    result: &mut String,
    value: Value<'js>,
    options: &FormatOptions<'js>,
) -> Result<()> {
    format_raw_inner(result, value, options, &mut HashSet::default(), 0)?;
    Ok(())
}

fn format_raw_inner<'js>(
    result: &mut String,
    value: Value<'js>,
    options: &FormatOptions<'js>,
    visited: &mut HashSet<usize>,
    depth: usize,
) -> Result<()> {
    let value_type = value.type_of();

    let color_enabled = options.color;
    let is_root = depth == 0;

    match value_type {
        Type::Uninitialized | Type::Null => {
            if color_enabled {
                Color::BOLD.push(result);
            }
            result.push_str("null")
        },
        Type::Undefined => {
            if color_enabled {
                Color::BLACK.push(result);
            }
            result.push_str("undefined")
        },
        Type::Bool => {
            if color_enabled {
                Color::YELLOW.push(result);
            }
            let bool_str = if unsafe { value.as_bool().unwrap_unchecked() } {
                "true"
            } else {
                "false"
            };
            result.push_str(bool_str);
        },
        Type::BigInt => {
            if color_enabled {
                Color::YELLOW.push(result);
            }
            // A BigInt can be larger than i64, so print its decimal string
            let digits = value.get::<Coerced<String>>()?;
            result.push_str(&digits);
            result.push('n');
        },
        Type::Int => {
            if color_enabled {
                Color::YELLOW.push(result);
            }
            let mut buffer = itoa::Buffer::new();
            result.push_str(buffer.format(unsafe { value.as_int().unwrap_unchecked() }));
        },
        Type::Float => {
            if color_enabled {
                Color::YELLOW.push(result);
            }
            result.push_str(&float_to_string(unsafe {
                value.as_float().unwrap_unchecked()
            }));
        },
        Type::String => {
            //FIXME can be removed if https://github.com/DelSkayn/rquickjs/pull/447 is merged
            let lossy_string = get_lossy_string(value)?;
            format_raw_string_inner(result, lossy_string, !is_root, color_enabled);
        },
        Type::Symbol => {
            if color_enabled {
                Color::YELLOW.push(result);
            }
            let description = unsafe { value.as_symbol().unwrap_unchecked() }.description()?;
            result.push_str("Symbol(");
            // Symbol() has an undefined description
            if let Some(description) = description.as_string() {
                result.push_str(&description.to_string()?);
            }
            result.push(')');
        },
        Type::Function | Type::Constructor => {
            if color_enabled {
                Color::CYAN.push(result);
            }
            let obj = unsafe { value.as_object().unwrap_unchecked() };

            let name: String = obj.get(PredefinedAtom::Name).unwrap_or_default();

            let mut is_class = false;
            if obj.contains_key(PredefinedAtom::Prototype)? {
                let desc: Object = options
                    .get_own_property_desc_fn
                    .call((value, "prototype"))?;
                let writable: bool = desc.get(PredefinedAtom::Writable)?;
                is_class = !writable;
            }

            match (is_class, name.is_empty()) {
                (true, true) => result.push_str("[class (anonymous)]"),
                (true, false) => {
                    result.push_str("[class ");
                    result.push_str(&name);
                    result.push(']');
                },
                (false, true) => result.push_str("[Function (anonymous)]"),
                (false, false) => {
                    result.push_str("[Function: ");
                    result.push_str(&name);
                    result.push(']');
                },
            }
        },
        Type::Promise => {
            let promise = unsafe { value.as_promise().unwrap_unchecked() };
            let mut entry = String::new();
            options.current_depth.set(depth);
            match promise.state() {
                PromiseState::Pending => entry.push_str("<pending>"),
                PromiseState::Resolved => {
                    let value: Value = unsafe { promise.result().unwrap_unchecked() }?;
                    format_raw_inner(&mut entry, value, options, visited, depth + 1)?;
                },
                PromiseState::Rejected => {
                    let value: Error =
                        unsafe { promise.result::<Value>().unwrap_unchecked() }.unwrap_err();
                    let value = value.into_value(promise.ctx())?;
                    entry.push_str("<rejected> ");
                    format_raw_inner(&mut entry, value, options, visited, depth + 1)?;
                },
            }
            push_entries(result, options, "Promise {", "}", vec![entry], depth, None);
            return Ok(());
        },
        Type::Array | Type::Object | Type::Exception | Type::Proxy => {
            let hash = hash::default_hash(&value);
            if visited.contains(&hash) {
                if color_enabled {
                    Color::CYAN.push(result);
                }
                result.push_str(CIRCULAR);
                if color_enabled {
                    Color::reset(result);
                }
                return Ok(());
            }

            let obj = unsafe { value.as_object().unwrap_unchecked() };

            if value.is_error() {
                let name: String = obj.get(PredefinedAtom::Name)?;
                let message: String = obj.get(PredefinedAtom::Message)?;
                let stack: Result<String> = obj.get(PredefinedAtom::Stack);
                result.push_str(&name);
                if !message.is_empty() {
                    result.push_str(": ");
                    result.push_str(&message);
                }
                if color_enabled {
                    Color::BLACK.push(result);
                }

                if let Ok(stack) = stack {
                    for line in stack.trim_end().lines() {
                        result.push(newline(options));
                        push_indentation(result, depth);
                        result.push_str(line);
                    }
                }
                if color_enabled {
                    Color::reset(result);
                }
                return Ok(());
            }

            let mut class_name: Option<String> = None;
            let mut is_object = false;
            if value_type == Type::Object {
                is_object = true;
                class_name = get_class_name(&value)?;
                match class_name.as_deref() {
                    Some("Date") => {
                        if color_enabled {
                            Color::MAGENTA.push(result);
                        }
                        let iso_fn: Function = obj.get("toISOString").unwrap();
                        let str: String = iso_fn.call((This(value),))?;
                        result.push_str(&str);
                        if color_enabled {
                            Color::reset(result);
                        }
                        return Ok(());
                    },
                    Some("RegExp") => {
                        if color_enabled {
                            Color::RED.push(result);
                        }
                        let source: String = obj.get("source")?;
                        let flags: String = obj.get("flags")?;
                        result.push('/');
                        result.push_str(&source);
                        result.push('/');
                        result.push_str(&flags);
                        if color_enabled {
                            Color::reset(result);
                        }
                        return Ok(());
                    },
                    None | Some("") | Some("Object") => {
                        class_name = None;
                    },
                    _ => {},
                }
            }

            if depth < MAX_EXPANSION_DEPTH {
                visited.insert(hash);
                let mut prefix = String::new();
                let mut is_typed_array = false;
                if let Some(class_name) = class_name {
                    //TODO fix when quickjs-ng exposes these types
                    is_typed_array = matches!(
                        class_name.as_str(),
                        "Int8Array"
                            | "Uint8Array"
                            | "Uint8ClampedArray"
                            | "Int16Array"
                            | "Uint16Array"
                            | "Int32Array"
                            | "Uint32Array"
                            | "Int64Array"
                            | "Uint64Array"
                            | "Float32Array"
                            | "Float64Array"
                            | "Buffer"
                    );
                    prefix.push_str(&class_name);
                    if matches!(class_name.as_str(), "Map" | "Set") {
                        write_collection(result, obj, options, visited, depth, prefix)?;
                        visited.remove(&hash);
                        return Ok(());
                    }
                    if is_typed_array {
                        let length: usize = obj.get(PredefinedAtom::Length)?;
                        prefix.push('(');
                        prefix.push_str(itoa::Buffer::new().format(length));
                        prefix.push(')');
                    }
                    prefix.push(SPACING);
                }

                let is_array = is_typed_array || obj.is_array();

                let target = obj
                    .get::<_, Object>(options.custom_inspect_symbol.as_atom())
                    .unwrap_or_else(|_| obj.clone());
                write_object(result, &target, options, visited, depth, is_array, &prefix)?;
                visited.remove(&hash);
            } else {
                if color_enabled {
                    Color::CYAN.push(result);
                }
                result.push_str(if is_object { "[Object]" } else { "[Array]" });
            }
        },
        _ => {},
    }

    if color_enabled {
        Color::reset(result);
    }

    Ok(())
}

pub use llrt_utils::bytes::get_lossy_string;

fn format_raw_string(result: &mut String, value: String, options: &FormatOptions<'_>) {
    format_raw_string_inner(result, value, false, options.color);
}

fn format_raw_string_inner(result: &mut String, value: String, quoted: bool, color_enabled: bool) {
    if quoted {
        if color_enabled {
            Color::GREEN.push(result);
        }
        push_quoted(result, &value);
    } else {
        result.push_str(&value);
    }
}

fn push_quoted(result: &mut String, value: &str) {
    let quote = if !value.contains('\'') {
        '\''
    } else if !value.contains('"') {
        '"'
    } else if !value.contains('`') && !value.contains("${") {
        '`'
    } else {
        '\''
    };
    result.push(quote);
    for char in value.chars() {
        match char {
            '\n' => result.push_str("\\n"),
            '\t' => result.push_str("\\t"),
            '\r' => result.push_str("\\r"),
            '\u{8}' => result.push_str("\\b"),
            '\u{c}' => result.push_str("\\f"),
            '\\' => result.push_str("\\\\"),
            char if char == quote => {
                result.push('\\');
                result.push(char);
            },
            char if (char as u32) < 0x20 || (0x7f..=0x9f).contains(&(char as u32)) => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                result.push_str("\\x");
                result.push(HEX[(char as usize) >> 4] as char);
                result.push(HEX[(char as usize) & 0xf] as char);
            },
            char => result.push(char),
        }
    }
    result.push(quote);
}

fn push_key(result: &mut String, key: &str) {
    let mut chars = key.chars();
    let identifier = chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|char| char.is_ascii_alphanumeric() || char == '_');
    if identifier {
        result.push_str(key);
    } else {
        push_quoted(result, key);
    }
}

fn write_object<'js>(
    result: &mut String,
    obj: &Object<'js>,
    options: &FormatOptions<'js>,
    visited: &mut HashSet<usize>,
    depth: usize,
    is_array: bool,
    prefix: &str,
) -> Result<()> {
    let mut keys: Vec<String> = obj.keys::<String>().flatten().collect();
    let mut filter_functions = false;
    if !is_array && keys.is_empty() {
        // Clear any pending exception from JS_GetOwnPropertyNames (e.g. on Proxy objects)
        let ctx = obj.ctx();
        ctx.catch();
        // Try Object.keys() which correctly handles Proxy objects
        let proxy_keys: Option<Vec<String>> = ctx
            .globals()
            .get::<_, Object>("Object")
            .ok()
            .and_then(|o| o.get::<_, Function>("keys").ok())
            .and_then(|f| f.call::<_, Vec<String>>((obj.clone(),)).ok());
        match proxy_keys {
            Some(proxy_keys) if !proxy_keys.is_empty() => keys = proxy_keys,
            _ => {
                if let Some(proto) = obj.get_prototype() {
                    if proto != options.object_prototype {
                        keys = proto.own_keys(options.object_filter).flatten().collect();
                        filter_functions = true;
                    }
                }
            },
        }
    }

    let (open, close) = if is_array { ("[", "]") } else { ("{", "}") };
    let mut entries = Vec::new();
    let mut numbers = true;
    let mut items = 0;
    let mut hidden = 0;
    options.current_depth.set(depth);
    for key in keys {
        let index = is_array && key.parse::<u32>().is_ok();
        if index && items == MAX_ARRAY_LENGTH {
            hidden += 1;
            continue;
        }
        let value: Value = obj.get::<&String, _>(&key)?;
        if value.is_function() && filter_functions {
            continue;
        }
        let mut entry = String::new();
        if index {
            items += 1;
            numbers &= value.is_number() || value.is_big_int();
        } else {
            push_key(&mut entry, &key);
            entry.push_str(": ");
        }
        format_raw_inner(&mut entry, value, options, visited, depth + 1)?;
        entries.push(entry);
    }
    if hidden > 0 {
        entries.insert(items, more_items(hidden));
    }
    if entries.is_empty() {
        result.push_str(prefix);
        result.push_str(open);
        result.push_str(close);
        return Ok(());
    }
    let group = is_array.then_some((numbers, hidden > 0));
    push_entries(result, options, &[prefix, open].concat(), close, entries, depth, group);
    Ok(())
}

fn write_collection<'js>(
    result: &mut String,
    obj: &Object<'js>,
    options: &FormatOptions<'js>,
    visited: &mut HashSet<usize>,
    depth: usize,
    mut prefix: String,
) -> Result<()> {
    let is_map = prefix == "Map";
    let from: Function = obj.ctx().globals().get::<_, Object>("Array")?.get("from")?;
    let items: Vec<Value> = from.call((obj.clone(),))?;
    prefix.push('(');
    prefix.push_str(itoa::Buffer::new().format(items.len()));
    prefix.push_str(") {");
    if items.is_empty() {
        result.push_str(&prefix);
        result.push('}');
        return Ok(());
    }
    options.current_depth.set(depth);
    let mut entries = Vec::new();
    let length = items.len();
    for item in items.into_iter().take(MAX_ARRAY_LENGTH) {
        let mut entry = String::new();
        if is_map {
            let pair: Vec<Value> = item.get()?;
            let mut pair = pair.into_iter();
            let (key, value) = (pair.next(), pair.next());
            format_raw_inner(&mut entry, key.unwrap_or(item.clone()), options, visited, depth + 1)?;
            entry.push_str(" => ");
            if let Some(value) = value {
                format_raw_inner(&mut entry, value, options, visited, depth + 1)?;
            }
        } else {
            format_raw_inner(&mut entry, item, options, visited, depth + 1)?;
        }
        entries.push(entry);
    }
    if length > MAX_ARRAY_LENGTH {
        entries.push(more_items(length - MAX_ARRAY_LENGTH));
    }
    push_entries(result, options, &prefix, "}", entries, depth, None);
    Ok(())
}

fn more_items(count: usize) -> String {
    let mut text = String::from("... ");
    text.push_str(itoa::Buffer::new().format(count));
    text.push_str(if count > 1 { " more items" } else { " more item" });
    text
}

fn width(text: &str) -> usize {
    text.chars().count()
}

fn below_break_length(entries: &[String], start: usize) -> bool {
    let mut total = entries.len() + start;
    if total + entries.len() > BREAK_LENGTH {
        return false;
    }
    for entry in entries {
        total += width(entry);
        if total > BREAK_LENGTH {
            return false;
        }
    }
    true
}

fn group_entries(
    entries: Vec<String>,
    indentation: usize,
    numbers: bool,
    more: bool,
) -> Vec<String> {
    const SEPARATOR: usize = 2;
    let count = entries.len() - usize::from(more);
    let lengths: Vec<usize> = entries[..count].iter().map(|entry| width(entry)).collect();
    let total: usize = lengths.iter().map(|length| length + SEPARATOR).sum();
    let max_length = lengths.iter().copied().max().unwrap_or(0);
    let actual_max = max_length + SEPARATOR;
    if actual_max * 3 + indentation >= BREAK_LENGTH
        || (total as f64 / actual_max as f64 <= 5.0 && max_length > 6)
    {
        return entries;
    }
    let bias = (actual_max as f64 - total as f64 / entries.len() as f64).sqrt();
    let biased_max = (actual_max as f64 - 3.0 - bias).max(1.0);
    let columns = ((2.5 * biased_max * count as f64).sqrt() / biased_max)
        .round()
        .min(((BREAK_LENGTH - indentation) / actual_max) as f64)
        .min((COMPACT * 4) as f64)
        .min(15.0) as usize;
    if columns <= 1 {
        return entries;
    }
    let widths: Vec<usize> = (0..columns)
        .map(|column| {
            lengths.iter().skip(column).step_by(columns).copied().max().unwrap_or(0) + SEPARATOR
        })
        .collect();
    let pad = |line: &mut String, text: &str, size: usize| {
        let fill = " ".repeat(size.saturating_sub(width(text)));
        if numbers {
            line.push_str(&fill);
            line.push_str(text);
        } else {
            line.push_str(text);
            line.push_str(&fill);
        }
    };
    let mut grouped = Vec::new();
    for start in (0..count).step_by(columns) {
        let end = (start + columns).min(count);
        let mut line = String::new();
        for (index, entry) in entries[start..end - 1].iter().enumerate() {
            pad(&mut line, &[entry, ", "].concat(), widths[index]);
        }
        let last = &entries[end - 1];
        if numbers {
            pad(&mut line, last, widths[end - 1 - start] - SEPARATOR);
        } else {
            line.push_str(last);
        }
        grouped.push(line);
    }
    if more {
        grouped.push(entries[count].clone());
    }
    grouped
}

fn push_entries(
    result: &mut String,
    options: &FormatOptions<'_>,
    open: &str,
    close: &str,
    mut entries: Vec<String>,
    depth: usize,
    group: Option<(bool, bool)>,
) {
    let indentation = depth * 2;
    let count = entries.len();
    if let Some((numbers, more)) = group {
        if count > 6 {
            entries = group_entries(entries, indentation, numbers, more);
        }
    }
    if options.current_depth.get() - depth < COMPACT && count == entries.len() {
        let start = entries.len() + indentation + width(open) + 10;
        if below_break_length(&entries, start) {
            let joined = entries.join(", ");
            if !joined.contains('\n') {
                result.push_str(open);
                result.push(SPACING);
                result.push_str(&joined);
                result.push(SPACING);
                result.push_str(close);
                return;
            }
        }
    }
    result.push_str(open);
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            result.push(',');
        }
        result.push(newline(options));
        push_indentation(result, depth + 1);
        result.push_str(entry);
    }
    result.push(newline(options));
    push_indentation(result, depth);
    result.push_str(close);
}

fn newline(options: &FormatOptions<'_>) -> char {
    if options.newline {
        NEWLINE
    } else {
        CARRIAGE_RETURN
    }
}

#[inline(always)]
fn push_indentation(result: &mut String, depth: usize) {
    for _ in 0..depth {
        result.push_str("  ");
    }
}

pub fn replace_newline_with_carriage_return(result: &mut str) {
    //OK since we just modify newlines
    let str_bytes = unsafe { result.as_bytes_mut() };

    //modify \n inside of strings, stacks etc
    let mut pos = 0;
    while let Some(index) = str_bytes[pos..].iter().position(|b| *b == b'\n') {
        str_bytes[pos + index] = b'\r';
        pos += index + 1; // Move the position after the found '\n'
    }
}

pub fn print_error_and_exit<'js>(ctx: &Ctx<'js>, err: CaughtError<'js>) -> ! {
    use std::fmt::Write;

    let mut error_str = String::new();
    write!(error_str, "Error: {:?}", err).unwrap();

    if let Ok(error) = err.into_value(ctx) {
        if print_error(ctx, Rest(vec![error.clone()])).is_err() {
            eprintln!("{}", error_str);
        };
        if cfg!(test) {
            panic!("{:?}", error);
        } else {
            exit(1)
        }
    } else if cfg!(test) {
        panic!("{}", error_str);
    } else {
        eprintln!("{}", error_str);
        exit(1)
    };
}

pub fn print_job_error_and_exit<'js>(ctx: &Ctx<'js>, err: &JobError) -> ! {
    match err.into_value(ctx) {
        Ok(value) => print_error_and_exit(ctx, CaughtError::Value(value)),
        Err(err) => {
            eprintln!("Failed to read queued job error: {err}");
            exit(1)
        },
    }
}

fn print_error<'js>(ctx: &Ctx<'js>, args: Rest<Value<'js>>) -> Result<()> {
    let is_tty = stderr().is_terminal();
    let mut result = String::new();

    let mut options = FormatOptions::new(ctx, is_tty, true)?;
    build_formatted_string(&mut result, ctx, args, &mut options)?;

    result.push(NEWLINE);

    //we don't care if output is interrupted
    let _ = stderr().write_all(result.as_bytes());

    Ok(())
}
