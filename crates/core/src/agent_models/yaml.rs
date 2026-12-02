//! A YAML value as the canonical agent's frontmatter types it, and the ordered map keyed by such values.

/// An integer of any size, held exactly: a sign and the magnitude as little-endian 32-bit limbs with no high
/// zero limb, so zero is the empty magnitude and never negative and equal integers are equal values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YamlInt {
    negative: bool,
    limbs: Vec<u32>,
}

impl YamlInt {
    /// The integer of a sign and little-endian limbs; a high zero limb and the sign of zero are dropped.
    pub fn from_parts(negative: bool, mut limbs: Vec<u32>) -> YamlInt {
        while limbs.last() == Some(&0) {
            limbs.pop();
        }
        let negative = negative && !limbs.is_empty();
        YamlInt { negative, limbs }
    }

    /// Whether the integer is below zero.
    pub fn is_negative(&self) -> bool {
        self.negative
    }

    /// The magnitude as little-endian limbs.
    pub fn limbs(&self) -> &[u32] {
        &self.limbs
    }

    /// The integer a finite float with no fractional part is equal to; `None` for any other float.
    fn from_integral_float(value: f64) -> Option<YamlInt> {
        if !value.is_finite() || value.fract() != 0.0 {
            return None;
        }
        let bits = value.to_bits();
        let negative = bits >> 63 == 1;
        let exponent = ((bits >> 52) & 0x7ff) as i64;
        let fraction = bits & ((1 << 52) - 1);
        if exponent == 0 {
            // A subnormal or zero: integral only as zero.
            return Some(YamlInt::from_parts(false, Vec::new()));
        }
        let mantissa = fraction | (1 << 52);
        let shift = exponent - 1075;
        let magnitude = if shift >= 0 {
            shift_left(mantissa, shift as usize)
        } else {
            {
                // An integral float of exponent below 52 has the fraction bits clear, so none is lost.
                let whole = mantissa >> -shift;
                vec![whole as u32, (whole >> 32) as u32]
            }
        };
        Some(YamlInt::from_parts(negative, magnitude))
    }
}

impl From<i128> for YamlInt {
    fn from(value: i128) -> YamlInt {
        let magnitude = value.unsigned_abs();
        let limbs = (0..4).map(|i| (magnitude >> (32 * i)) as u32).collect();
        YamlInt::from_parts(value < 0, limbs)
    }
}

fn shift_left(value: u64, shift: usize) -> Vec<u32> {
    let mut limbs = vec![0u32; shift / 32];
    let wide = u128::from(value) << (shift % 32);
    limbs.extend((0..3).map(|i| (wide >> (32 * i)) as u32));
    limbs
}

/// A calendar date: year, month, and day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YamlDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

/// A date and a time of day, with the offset from UTC in seconds when the text gave one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YamlTimestamp {
    pub date: YamlDate,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub microsecond: u32,
    pub offset_seconds: Option<i32>,
}

/// A YAML value, one variant for each type the frontmatter reader gives a value.
#[derive(Debug, Clone, PartialEq)]
pub enum YamlValue {
    Null,
    Bool(bool),
    Int(YamlInt),
    Float(f64),
    String(String),
    Bytes(Vec<u8>),
    Date(YamlDate),
    Timestamp(YamlTimestamp),
    Sequence(Vec<YamlValue>),
    Mapping(YamlMapping),
    Set(Vec<YamlValue>),
    /// The key and value pairs of `!!omap`.
    Omap(Vec<(YamlValue, YamlValue)>),
    /// The key and value pairs of `!!pairs`.
    Pairs(Vec<(YamlValue, YamlValue)>),
}

/// The type of a value, as a parse error names the type it found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YamlType {
    Null,
    Bool,
    Int,
    Float,
    String,
    Bytes,
    Date,
    Timestamp,
    Sequence,
    Mapping,
    Set,
    Omap,
    Pairs,
}

impl YamlValue {
    /// The type of the value.
    pub fn yaml_type(&self) -> YamlType {
        match self {
            YamlValue::Null => YamlType::Null,
            YamlValue::Bool(_) => YamlType::Bool,
            YamlValue::Int(_) => YamlType::Int,
            YamlValue::Float(_) => YamlType::Float,
            YamlValue::String(_) => YamlType::String,
            YamlValue::Bytes(_) => YamlType::Bytes,
            YamlValue::Date(_) => YamlType::Date,
            YamlValue::Timestamp(_) => YamlType::Timestamp,
            YamlValue::Sequence(_) => YamlType::Sequence,
            YamlValue::Mapping(_) => YamlType::Mapping,
            YamlValue::Set(_) => YamlType::Set,
            YamlValue::Omap(_) => YamlType::Omap,
            YamlValue::Pairs(_) => YamlType::Pairs,
        }
    }
}

/// Whether two values are one key: the numbers `true`, `1`, and `1.0` are one, an int and a float of one value
/// are one, and a float that is not a number is no key's equal, itself included.
fn same_key(left: &YamlValue, right: &YamlValue) -> bool {
    match (number(left), number(right)) {
        (Some(Number::Int(a)), Some(Number::Int(b))) => a == b,
        (Some(Number::Fraction(a)), Some(Number::Fraction(b))) => a == b,
        (Some(_), _) | (_, Some(_)) => false,
        (None, None) => left == right,
    }
}

enum Number {
    Int(YamlInt),
    Fraction(f64),
}

/// The numeric value of a bool, int, or float, an integral float as the int it equals.
fn number(value: &YamlValue) -> Option<Number> {
    match value {
        YamlValue::Bool(flag) => Some(Number::Int(YamlInt::from(i128::from(*flag)))),
        YamlValue::Int(int) => Some(Number::Int(int.clone())),
        YamlValue::Float(float) => Some(match YamlInt::from_integral_float(*float) {
            Some(int) => Number::Int(int),
            None => Number::Fraction(*float),
        }),
        _ => None,
    }
}

/// An ordered map whose keys are YAML values, not strings: `on:` is the key `true` and `1:` the key `1`.
///
/// A key inserted again keeps its first place and takes the last value.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct YamlMapping {
    entries: Vec<(YamlValue, YamlValue)>,
}

impl YamlMapping {
    /// An empty mapping.
    pub fn new() -> YamlMapping {
        YamlMapping::default()
    }

    /// Sets the value of a key and returns the value it replaced; a key already present keeps its place and its
    /// first spelling.
    pub fn insert(&mut self, key: YamlValue, value: YamlValue) -> Option<YamlValue> {
        match self
            .entries
            .iter_mut()
            .find(|(held, _)| same_key(held, &key))
        {
            Some((_, held)) => Some(std::mem::replace(held, value)),
            None => {
                self.entries.push((key, value));
                None
            }
        }
    }

    /// The value of a key.
    pub fn get(&self, key: &YamlValue) -> Option<&YamlValue> {
        self.entries
            .iter()
            .find(|(held, _)| same_key(held, key))
            .map(|(_, value)| value)
    }

    /// The entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&YamlValue, &YamlValue)> {
        self.entries.iter().map(|(key, value)| (key, value))
    }

    /// How many entries the mapping holds.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the mapping holds no entry.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(value: i128) -> YamlValue {
        YamlValue::Int(YamlInt::from(value))
    }

    fn text(value: &str) -> YamlValue {
        YamlValue::String(value.to_string())
    }

    fn entries(mapping: &YamlMapping) -> Vec<(YamlValue, YamlValue)> {
        mapping
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    #[test]
    fn true_one_and_one_point_zero_are_one_key() {
        let mut mapping = YamlMapping::new();
        mapping.insert(YamlValue::Bool(true), text("a"));
        mapping.insert(int(1), text("b"));
        mapping.insert(YamlValue::Float(1.0), text("c"));
        assert_eq!(entries(&mapping), vec![(YamlValue::Bool(true), text("c"))]);
    }

    #[test]
    fn false_zero_and_zero_point_zero_are_one_key() {
        let mut mapping = YamlMapping::new();
        mapping.insert(YamlValue::Bool(false), text("a"));
        mapping.insert(int(0), text("b"));
        mapping.insert(YamlValue::Float(0.0), text("c"));
        mapping.insert(YamlValue::Float(-0.0), text("d"));
        assert_eq!(entries(&mapping), vec![(YamlValue::Bool(false), text("d"))]);
    }

    #[test]
    fn a_string_and_an_int_are_two_keys() {
        let mut mapping = YamlMapping::new();
        mapping.insert(text("1"), text("a"));
        mapping.insert(int(1), text("b"));
        assert_eq!(mapping.len(), 2);
    }

    #[test]
    fn distinct_keys_keep_their_insertion_order() {
        let mut mapping = YamlMapping::new();
        for (key, value) in [("b", 1), ("a", 2), ("c", 3)] {
            mapping.insert(text(key), int(value));
        }
        mapping.insert(text("a"), int(9));
        let keys: Vec<_> = mapping.iter().map(|(key, _)| key.clone()).collect();
        assert_eq!(keys, vec![text("b"), text("a"), text("c")]);
        assert_eq!(mapping.get(&text("a")), Some(&int(9)));
    }

    #[test]
    fn a_big_int_and_the_float_of_its_value_are_one_key() {
        let two_64 = 1i128 << 64;
        let mut mapping = YamlMapping::new();
        mapping.insert(int(two_64), text("a"));
        mapping.insert(YamlValue::Float(18446744073709551616.0), text("b"));
        assert_eq!(mapping.len(), 1);
        mapping.insert(int(two_64 + 1), text("c"));
        assert_eq!(mapping.len(), 2);
    }

    #[test]
    fn a_huge_float_equals_its_exact_int() {
        let mut mapping = YamlMapping::new();
        mapping.insert(int(1i128 << 100), text("a"));
        mapping.insert(YamlValue::Float(2f64.powi(100)), text("b"));
        mapping.insert(YamlValue::Float(-(2f64.powi(100))), text("c"));
        assert_eq!(mapping.len(), 2);
    }

    #[test]
    fn a_fractional_float_is_no_int() {
        let mut mapping = YamlMapping::new();
        mapping.insert(YamlValue::Float(1.5), text("a"));
        mapping.insert(YamlValue::Float(1.5), text("b"));
        mapping.insert(int(1), text("c"));
        assert_eq!(mapping.len(), 2);
        assert_eq!(mapping.get(&YamlValue::Float(1.5)), Some(&text("b")));
    }

    #[test]
    fn a_nan_is_no_keys_equal() {
        let mut mapping = YamlMapping::new();
        mapping.insert(YamlValue::Float(f64::NAN), text("a"));
        mapping.insert(YamlValue::Float(f64::NAN), text("b"));
        assert_eq!(mapping.len(), 2);
    }

    #[test]
    fn yaml_type_is_distinct_for_each_variant() {
        let date = YamlDate {
            year: 2024,
            month: 1,
            day: 1,
        };
        let values = [
            YamlValue::Null,
            YamlValue::Bool(true),
            int(1),
            YamlValue::Float(1.0),
            text("a"),
            YamlValue::Bytes(vec![1]),
            YamlValue::Date(date),
            YamlValue::Timestamp(YamlTimestamp {
                date,
                hour: 0,
                minute: 0,
                second: 0,
                microsecond: 0,
                offset_seconds: None,
            }),
            YamlValue::Sequence(Vec::new()),
            YamlValue::Mapping(YamlMapping::new()),
            YamlValue::Set(Vec::new()),
            YamlValue::Omap(Vec::new()),
            YamlValue::Pairs(Vec::new()),
        ];
        let types: Vec<YamlType> = values.iter().map(YamlValue::yaml_type).collect();
        for (i, left) in types.iter().enumerate() {
            for right in &types[i + 1..] {
                assert_ne!(left, right);
            }
        }
        assert_eq!(types.len(), 13);
    }
}
