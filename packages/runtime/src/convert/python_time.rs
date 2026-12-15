//! Python `datetime` and `date` values, and the RFC 3339 text that Serde
//! writes and reads for a contract's date-times and dates.
//!
//! A value is read through cached C descriptor getters and constructed from
//! the bytes that `pickle` keeps for it, so a crossing calls neither
//! `isoformat` nor the argument parser of a constructor.

use std::ptr;

use chrono::{DateTime, Datelike, NaiveDate, Timelike};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyBytes, PyDict, PyString, PyType};
use pyo3::{ffi, intern};

use super::python_plan::SlotGetter;
use super::short_text::{Full, ShortText};

/// Cached `datetime.datetime` type, its `datetime.UTC` sentinel, and its C getters.
struct DateTimeApi {
    class: Py<PyType>,
    python_utc: Py<PyAny>,
    year: SlotGetter,
    month: SlotGetter,
    day: SlotGetter,
    hour: SlotGetter,
    minute: SlotGetter,
    second: SlotGetter,
    microsecond: SlotGetter,
    tzinfo: SlotGetter,
}

/// Cached `datetime.date` type and its C getters.
struct DateApi {
    class: Py<PyType>,
    year: SlotGetter,
    month: SlotGetter,
    day: SlotGetter,
}

fn datetime_api(py: Python<'_>) -> PyResult<&'static DateTimeApi> {
    static API: PyOnceLock<DateTimeApi> = PyOnceLock::new();
    API.get_or_try_init(py, || {
        let module = py.import(intern!(py, "datetime"))?;
        let class = module
            .getattr(intern!(py, "datetime"))?
            .cast_into::<PyType>()?;
        let python_utc = module.getattr(intern!(py, "UTC"))?.unbind();
        let year = SlotGetter::require(&class, intern!(py, "year"))?;
        let month = SlotGetter::require(&class, intern!(py, "month"))?;
        let day = SlotGetter::require(&class, intern!(py, "day"))?;
        let hour = SlotGetter::require(&class, intern!(py, "hour"))?;
        let minute = SlotGetter::require(&class, intern!(py, "minute"))?;
        let second = SlotGetter::require(&class, intern!(py, "second"))?;
        let microsecond = SlotGetter::require(&class, intern!(py, "microsecond"))?;
        let tzinfo = SlotGetter::require(&class, intern!(py, "tzinfo"))?;
        Ok(DateTimeApi {
            class: class.unbind(),
            python_utc,
            year,
            month,
            day,
            hour,
            minute,
            second,
            microsecond,
            tzinfo,
        })
    })
}

fn date_api(py: Python<'_>) -> PyResult<&'static DateApi> {
    static API: PyOnceLock<DateApi> = PyOnceLock::new();
    API.get_or_try_init(py, || {
        let class = py
            .import(intern!(py, "datetime"))?
            .getattr(intern!(py, "date"))?
            .cast_into::<PyType>()?;
        let year = SlotGetter::require(&class, intern!(py, "year"))?;
        let month = SlotGetter::require(&class, intern!(py, "month"))?;
        let day = SlotGetter::require(&class, intern!(py, "day"))?;
        Ok(DateApi {
            class: class.unbind(),
            year,
            month,
            day,
        })
    })
}

/// Construct one Pydantic `TzInfo` for `seconds` offset from UTC.
fn make_tzinfo(py: Python<'_>, seconds: i32) -> PyResult<Bound<'_, PyAny>> {
    static TZINFO: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    TZINFO
        .import(py, "pydantic_core", "TzInfo")?
        .call1((seconds,))
}

/// Cached Pydantic `TzInfo(0)` for UTC, initialized lazily on first use.
fn utc_tzinfo(py: Python<'_>) -> PyResult<&'static Py<PyAny>> {
    static UTC: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    UTC.get_or_try_init(py, || make_tzinfo(py, 0).map(Bound::unbind))
}

/// Pydantic's `TzInfo` for a non-zero offset from UTC, cached per offset.
fn non_utc_tzinfo(py: Python<'_>, seconds: i32) -> PyResult<Bound<'_, PyAny>> {
    static ZONES: PyOnceLock<Py<PyDict>> = PyOnceLock::new();
    let zones = ZONES.get_or_init(py, || PyDict::new(py).unbind()).bind(py);
    if let Some(zone) = zones.get_item(seconds)? {
        return Ok(zone);
    }
    let zone = make_tzinfo(py, seconds)?;
    zones.set_item(seconds, &zone)?;
    Ok(zone)
}

impl From<Full> for PyErr {
    fn from(_: Full) -> Self {
        PyValueError::new_err("the date or time is out of range")
    }
}

/// The RFC 3339 text of `value`, as `isoformat` writes it, when `value` is
/// exactly a `datetime`, or `None` for any other object. A naive `datetime`
/// has no offset, which Rust's date-times do not read.
///
/// # Errors
///
/// Returns a Python error when reading a field or the offset fails, or
/// `ValueError` for an offset with microseconds.
pub(crate) fn date_time_text(value: &Bound<'_, PyAny>) -> PyResult<Option<ShortText>> {
    let py = value.py();
    let api = datetime_api(py)?;
    let value_ptr = value.as_ptr();
    // SAFETY: both `value` and `api.class` are live Python objects under the GIL.
    if unsafe { ffi::Py_TYPE(value_ptr) != api.class.as_ptr().cast() } {
        return Ok(None);
    }
    // Check awareness first so naive datetimes skip field extraction and fall
    // back to Pydantic's error directly.
    let Some(offset) = offset(value, api)? else {
        return Ok(None);
    };
    let class_ptr = api.class.as_ptr();
    let mut text = ShortText::new();
    text.digits(api.year.get_u32(py, value_ptr, class_ptr)?, 4)?;
    text.push(b'-')?;
    text.digits(api.month.get_u32(py, value_ptr, class_ptr)?, 2)?;
    text.push(b'-')?;
    text.digits(api.day.get_u32(py, value_ptr, class_ptr)?, 2)?;
    text.push(b'T')?;
    text.digits(api.hour.get_u32(py, value_ptr, class_ptr)?, 2)?;
    text.push(b':')?;
    text.digits(api.minute.get_u32(py, value_ptr, class_ptr)?, 2)?;
    text.push(b':')?;
    text.digits(api.second.get_u32(py, value_ptr, class_ptr)?, 2)?;
    let microsecond = api.microsecond.get_u32(py, value_ptr, class_ptr)?;
    if microsecond != 0 {
        text.push(b'.')?;
        text.digits(microsecond, 6)?;
    }
    text.push(if offset < 0 { b'-' } else { b'+' })?;
    let offset = offset.unsigned_abs();
    text.digits(offset / 3600, 2)?;
    text.push(b':')?;
    text.digits(offset / 60 % 60, 2)?;
    if offset % 60 != 0 {
        text.push(b':')?;
        text.digits(offset % 60, 2)?;
    }
    Ok(Some(text))
}

/// The `YYYY-MM-DD` text of `value` when it is exactly a `date`, or `None`
/// for any other object, such as a `datetime`.
///
/// # Errors
///
/// Returns a Python error when reading a field fails.
pub(crate) fn date_text(value: &Bound<'_, PyAny>) -> PyResult<Option<ShortText>> {
    let py = value.py();
    let api = date_api(py)?;
    let value_ptr = value.as_ptr();
    // SAFETY: both `value` and `api.class` are live Python objects under the GIL.
    if unsafe { ffi::Py_TYPE(value_ptr) != api.class.as_ptr().cast() } {
        return Ok(None);
    }
    let class_ptr = api.class.as_ptr();
    let mut text = ShortText::new();
    text.digits(api.year.get_u32(py, value_ptr, class_ptr)?, 4)?;
    text.push(b'-')?;
    text.digits(api.month.get_u32(py, value_ptr, class_ptr)?, 2)?;
    text.push(b'-')?;
    text.digits(api.day.get_u32(py, value_ptr, class_ptr)?, 2)?;
    Ok(Some(text))
}

/// The offset from UTC of a `datetime`, in seconds, or `None` when it is
/// naive. UTC from Python or from this module needs no call.
fn offset(value: &Bound<'_, PyAny>, api: &DateTimeApi) -> PyResult<Option<i32>> {
    let py = value.py();
    let zone = api.tzinfo.get(py, value.as_ptr(), api.class.as_ptr())?;
    let zone_ptr = zone.as_ptr();
    // SAFETY: `Py_None()` is a valid pointer to the singleton `None` object.
    if zone_ptr == unsafe { ffi::Py_None() } {
        return Ok(None);
    }
    if zone_ptr == api.python_utc.as_ptr() || zone_ptr == utc_tzinfo(py)?.as_ptr() {
        return Ok(Some(0));
    }
    let delta = value.call_method0(intern!(py, "utcoffset"))?;
    if delta.is_none() {
        return Ok(None);
    }
    let part = |name: &Bound<'_, PyString>| -> PyResult<i32> { delta.getattr(name)?.extract() };
    if part(intern!(py, "microseconds"))? != 0 {
        return Err(PyValueError::new_err(
            "an offset from UTC with microseconds has no RFC 3339 text",
        ));
    }
    Ok(Some(
        part(intern!(py, "days"))? * 86_400 + part(intern!(py, "seconds"))?,
    ))
}

/// The `datetime` of RFC 3339 text, to the microsecond, as Pydantic reads it.
///
/// # Errors
///
/// Returns `ValueError` for text that is not RFC 3339, or for a year that
/// Python does not hold.
pub(crate) fn date_time<'py>(py: Python<'py>, text: &str) -> PyResult<Bound<'py, PyAny>> {
    let (state, offset_seconds) = match parse_rfc3339_fast(text) {
        Some(parsed) => parsed,
        None => parse_rfc3339_slow(text)?,
    };
    let api = datetime_api(py)?;
    let bytes = PyBytes::new(py, &state);
    let owned_zone;
    let zone_ptr = if offset_seconds == 0 {
        utc_tzinfo(py)?.as_ptr()
    } else {
        owned_zone = non_utc_tzinfo(py, offset_seconds)?;
        owned_zone.as_ptr()
    };
    // SAFETY: all pointers are valid live Python objects under the GIL, and
    // the varargs list is null-terminated as required by CPython.
    let result = unsafe {
        ffi::PyObject_CallFunctionObjArgs(
            api.class.as_ptr(),
            bytes.as_ptr(),
            zone_ptr,
            ptr::null_mut::<ffi::PyObject>(),
        )
    };
    // SAFETY: `PyObject_CallFunctionObjArgs` returns a new reference or null
    // with an exception set.
    unsafe { Bound::from_owned_ptr_or_err(py, result) }
}

/// The `date` of `YYYY-MM-DD` text.
///
/// # Errors
///
/// Returns `ValueError` for text that is not a date, or for a year that
/// Python does not hold.
pub(crate) fn date<'py>(py: Python<'py>, text: &str) -> PyResult<Bound<'py, PyAny>> {
    let state = match parse_date_fast(text) {
        Some(parsed) => parsed,
        None => parse_date_slow(text)?,
    };
    let api = date_api(py)?;
    let bytes = PyBytes::new(py, &state);
    // SAFETY: all pointers are valid live Python objects under the GIL, and
    // the varargs list is null-terminated as required by CPython.
    let result = unsafe {
        ffi::PyObject_CallFunctionObjArgs(
            api.class.as_ptr(),
            bytes.as_ptr(),
            ptr::null_mut::<ffi::PyObject>(),
        )
    };
    // SAFETY: `PyObject_CallFunctionObjArgs` returns a new reference or null
    // with an exception set.
    unsafe { Bound::from_owned_ptr_or_err(py, result) }
}

/// Fallback RFC 3339 parser via `chrono` for leap seconds, exotic offsets,
/// or invalid strings whose exact `chrono` error message we preserve.
#[cold]
#[inline(never)]
fn parse_rfc3339_slow(text: &str) -> PyResult<([u8; 10], i32)> {
    let parsed = DateTime::parse_from_rfc3339(text)
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    // A leap second's nanoseconds run past one second.
    let microsecond = (parsed.nanosecond() % 1_000_000_000) / 1_000;
    let [_, micro_high, micro_middle, micro_low] = microsecond.to_be_bytes();
    let [year_high, year_low] = year(parsed.year())?;
    let state = [
        year_high,
        year_low,
        small(parsed.month()),
        small(parsed.day()),
        small(parsed.hour()),
        small(parsed.minute()),
        small(parsed.second()),
        micro_high,
        micro_middle,
        micro_low,
    ];
    Ok((state, parsed.offset().local_minus_utc()))
}

/// Fallback `YYYY-MM-DD` parser via `chrono` for non-standard inputs or errors.
#[cold]
#[inline(never)]
fn parse_date_slow(text: &str) -> PyResult<[u8; 4]> {
    let parsed: NaiveDate = text
        .parse()
        .map_err(|error: chrono::ParseError| PyValueError::new_err(error.to_string()))?;
    let [year_high, year_low] = year(parsed.year())?;
    Ok([
        year_high,
        year_low,
        small(parsed.month()),
        small(parsed.day()),
    ])
}

/// Fast ASCII parser for standard RFC 3339 timestamps
/// (`YYYY-MM-DDTHH:MM:SS[.frac](Z|+HH:MM|-HH:MM)`), returning CPython's
/// 10-byte pickled `datetime` state and UTC offset in seconds.
fn parse_rfc3339_fast(text: &str) -> Option<([u8; 10], i32)> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year_value = parse_digits_4(bytes[0], bytes[1], bytes[2], bytes[3])?;
    let month = parse_digits_2(bytes[5], bytes[6])?;
    let day = parse_digits_2(bytes[8], bytes[9])?;
    if year_value == 0
        || month == 0
        || month > 12
        || day == 0
        || day > days_in_month(year_value, month)
    {
        return None;
    }
    let hour = parse_digits_2(bytes[11], bytes[12])?;
    let minute = parse_digits_2(bytes[14], bytes[15])?;
    let second = parse_digits_2(bytes[17], bytes[18])?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut position = 19;
    let mut microsecond = 0_u32;
    if bytes.get(position) == Some(&b'.') {
        position += 1;
        let fraction_start = position;
        let mut scale = 100_000_u32;
        while let Some(&byte) = bytes.get(position) {
            if !byte.is_ascii_digit() {
                break;
            }
            if scale > 0 {
                microsecond += u32::from(byte - b'0') * scale;
                scale /= 10;
            }
            position += 1;
        }
        let fraction_len = position - fraction_start;
        if fraction_len == 0 || fraction_len > 9 {
            return None;
        }
    }
    let offset_seconds = match *bytes.get(position)? {
        b'Z' | b'z' => {
            if position + 1 != bytes.len() {
                return None;
            }
            0
        }
        sign @ (b'+' | b'-') => {
            if position + 6 != bytes.len() || bytes[position + 3] != b':' {
                return None;
            }
            let offset_hour = parse_digits_2(bytes[position + 1], bytes[position + 2])?;
            let offset_minute = parse_digits_2(bytes[position + 4], bytes[position + 5])?;
            if offset_hour > 23 || offset_minute > 59 {
                return None;
            }
            let total = i32::from(offset_hour) * 3600 + i32::from(offset_minute) * 60;
            if sign == b'-' { -total } else { total }
        }
        _ => return None,
    };
    let [year_high, year_low] = year_value.to_be_bytes();
    let [_, micro_high, micro_middle, micro_low] = microsecond.to_be_bytes();
    Some((
        [
            year_high,
            year_low,
            month,
            day,
            hour,
            minute,
            second,
            micro_high,
            micro_middle,
            micro_low,
        ],
        offset_seconds,
    ))
}

/// Fast ASCII parser for `YYYY-MM-DD`, returning CPython's 4-byte pickled
/// `date` state.
fn parse_date_fast(text: &str) -> Option<[u8; 4]> {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year_value = parse_digits_4(bytes[0], bytes[1], bytes[2], bytes[3])?;
    let month = parse_digits_2(bytes[5], bytes[6])?;
    let day = parse_digits_2(bytes[8], bytes[9])?;
    if year_value == 0
        || month == 0
        || month > 12
        || day == 0
        || day > days_in_month(year_value, month)
    {
        return None;
    }
    let [year_high, year_low] = year_value.to_be_bytes();
    Some([year_high, year_low, month, day])
}

#[inline]
fn parse_digits_2(first: u8, second: u8) -> Option<u8> {
    let high = first.wrapping_sub(b'0');
    let low = second.wrapping_sub(b'0');
    (high < 10 && low < 10).then_some(high * 10 + low)
}

#[inline]
fn parse_digits_4(first: u8, second: u8, third: u8, fourth: u8) -> Option<u16> {
    let high = parse_digits_2(first, second)?;
    let low = parse_digits_2(third, fourth)?;
    Some(u16::from(high) * 100 + u16::from(low))
}

#[inline]
fn days_in_month(year_value: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year_value.is_multiple_of(4) && !year_value.is_multiple_of(100))
                || year_value.is_multiple_of(400)
            {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// The two bytes of a year that Python holds, from 1 to 9999.
fn year(year: i32) -> PyResult<[u8; 2]> {
    u16::try_from(year)
        .ok()
        .filter(|year| (1..=9999).contains(year))
        .map(u16::to_be_bytes)
        .ok_or_else(|| PyValueError::new_err(format!("year {year} is out of range")))
}

/// A month, a day, an hour, a minute or a second, which fits a byte.
fn small(value: u32) -> u8 {
    u8::try_from(value).expect("chrono keeps each field of a date-time below 256")
}
