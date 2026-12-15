use crate::fb::ColumnType;
use byteorder::{ByteOrder, LittleEndian};
use chrono::{DateTime, Utc};
use cjseq::CityJSONFeature;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use tracing::{debug, warn};

// Schema for attributes. The key is the attribute name, the value is a tuple of the column index and the column type.
//
// This is a `BTreeMap`, not a `HashMap`, on purpose. It is not load-bearing
// for column order or column index: both `to_columns` (serializer.rs) and
// `encode_attributes_with_schema` (below) collect the schema into a `Vec` and
// `sort_by_key` on the stored column index before emitting anything, and the
// column index assigned at insert time comes from `self.len()`, a count that
// is independent of iteration order. The `BTreeMap` is defensive: it keeps
// callers that build a schema by iterating it directly (rather than going
// through the sorted accessors) from reintroducing `HashMap`'s randomly
// seeded per-process order and making the writer non-reproducible.
pub type AttributeSchema = BTreeMap<String, (u16, ColumnType)>;

pub trait AttributeSchemaMethods {
    /// Adds a column for each member of `attrs` the schema does not have yet,
    /// typed from its value. A `null` member says nothing about the type and
    /// adds no column.
    fn add_attributes(&mut self, attrs: &Map<String, Value>);

    /// Adds a column for each member of `attrs` the schema does not have yet,
    /// as [`add_attributes`](Self::add_attributes) does, except that a `null`
    /// member gets a `Json` column. That column holds the JSON text `null`,
    /// so the member survives a round trip. Use it for a schema that belongs
    /// to one set of attributes, such as a City Object's own columns.
    fn add_attributes_keeping_nulls(&mut self, attrs: &Map<String, Value>);
}

impl AttributeSchemaMethods for AttributeSchema {
    fn add_attributes(&mut self, attrs: &Map<String, Value>) {
        for (key, val) in attrs.iter() {
            if !self.contains_key(key) && !val.is_null() {
                if let Some(coltype) = guess_type(val) {
                    self.insert(key.clone(), (self.len() as u16, coltype));
                }
            }
        }
    }

    fn add_attributes_keeping_nulls(&mut self, attrs: &Map<String, Value>) {
        for (key, val) in attrs.iter() {
            if self.contains_key(key) {
                continue;
            }
            let coltype = if val.is_null() {
                Some(ColumnType::Json)
            } else {
                guess_type(val)
            };
            if let Some(coltype) = coltype {
                self.insert(key.clone(), (self.len() as u16, coltype));
            }
        }
    }
}

/// Whether `encode_attributes_with_schema` can store `val` in a column of
/// `coltype`. A `null` fits only a `Json` column, as the JSON text `null`:
/// every other type has no spelling for it.
pub(crate) fn fits_column(coltype: ColumnType, val: &Value) -> bool {
    !val.is_null() || coltype == ColumnType::Json
}

/// Naive type-guessing. You could use your schema or logic as in your Python code.
fn guess_type(value: &Value) -> Option<ColumnType> {
    match value {
        Value::Bool(_) => Some(ColumnType::Bool),
        Value::Number(n) => {
            if n.is_f64() {
                Some(ColumnType::Double)
            } else if n.is_u64() {
                Some(ColumnType::ULong)
            } else if n.is_i64() {
                Some(ColumnType::Long)
            } else {
                Some(ColumnType::ULong) // Fallback for unknown number type.
            }
        }
        Value::String(s) => {
            // Attempt to parse the string as an RFC3339 date.
            if chrono::DateTime::parse_from_rfc3339(s).is_ok() {
                Some(ColumnType::DateTime)
            } else {
                Some(ColumnType::String)
            }
        }
        Value::Array(_) => Some(ColumnType::Json),
        Value::Object(_) => Some(ColumnType::Json),
        _ => None,
    }
}

pub(crate) fn attr_size(coltype: &ColumnType, colval: &Value) -> usize {
    match *coltype {
        ColumnType::Byte => size_of::<i8>(),
        ColumnType::UByte => size_of::<u8>(),
        ColumnType::Bool => size_of::<u8>(),
        ColumnType::Short => size_of::<i16>(),
        ColumnType::UShort => size_of::<u16>(),
        ColumnType::Int => size_of::<i32>(),
        ColumnType::UInt => size_of::<u32>(),
        ColumnType::Long => size_of::<i64>(),
        ColumnType::ULong => size_of::<u64>(),
        ColumnType::Float => size_of::<f32>(),
        ColumnType::Double => size_of::<f64>(),
        ColumnType::String | ColumnType::DateTime => {
            size_of::<u32>() + colval.as_str().unwrap().len()
        }
        ColumnType::Json => {
            let json = serde_json::to_string(colval).unwrap_or_default();
            size_of::<u32>() + json.len()
        }
        ColumnType::Binary => size_of::<u32>() + colval.as_str().unwrap().len(), //TODO: check if this is correct
        _ => unreachable!(),
    }
}

pub(crate) fn encode_attributes_with_schema(
    attr: &Map<String, Value>,
    schema: &AttributeSchema,
) -> Vec<u8> {
    if attr.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut sorted_schema: Vec<_> = schema.iter().collect();
    sorted_schema.sort_by_key(|(_, (index, _))| *index);

    for (name, (index, coltype)) in sorted_schema {
        // A `null` member is written only to a `Json` column, as the text
        // `null`. In any other column it is skipped, as an absent one is.
        let Some(val) = attr.get(name).filter(|v| fits_column(*coltype, v)) else {
            continue;
        };

        let mut offset = out.len();
        let attr_size = attr_size(coltype, val);

        // Reserve space for index and value
        out.resize(offset + size_of::<u16>() + attr_size, 0);

        // Write index
        LittleEndian::write_u16(&mut out[offset..], *index);
        offset += size_of::<u16>();

        match *coltype {
            ColumnType::Bool => {
                let b = val.as_bool().unwrap_or(false);
                out[offset] = b as u8;
            }
            ColumnType::Int => {
                let i = val.as_i64().unwrap_or(0);
                LittleEndian::write_i32(&mut out[offset..], i as i32);
            }
            ColumnType::UInt => {
                let i = val.as_u64().unwrap_or(0);
                LittleEndian::write_u32(&mut out[offset..], i as u32);
            }
            ColumnType::Byte => {
                let b = val.as_i64().unwrap_or(0);
                out[offset] = b as u8;
            }
            ColumnType::UByte => {
                let b = val.as_u64().unwrap_or(0);
                out[offset] = b as u8;
            }

            ColumnType::Short => {
                let i = val.as_i64().unwrap_or(0);
                LittleEndian::write_i16(&mut out[offset..], i as i16);
            }
            ColumnType::UShort => {
                let i = val.as_u64().unwrap_or(0);
                LittleEndian::write_u16(&mut out[offset..], i as u16);
            }

            ColumnType::Long => {
                let i = val.as_i64().unwrap_or(0);
                LittleEndian::write_i64(&mut out[offset..], i);
            }
            ColumnType::ULong => {
                let i = val.as_u64().unwrap_or(0);
                LittleEndian::write_u64(&mut out[offset..], i);
            }
            ColumnType::Float => {
                let f = val.as_f64().unwrap_or(0.0);
                LittleEndian::write_f32(&mut out[offset..], f as f32);
            }
            ColumnType::Double => {
                let f = val.as_f64().unwrap_or(0.0);
                LittleEndian::write_f64(&mut out[offset..], f);
            }
            ColumnType::String | ColumnType::DateTime => {
                let s = val.as_str().unwrap_or("");
                LittleEndian::write_u32(&mut out[offset..], s.len() as u32);
                out[offset + size_of::<u32>()..offset + size_of::<u32>() + s.len()]
                    .copy_from_slice(s.as_bytes());
            }
            ColumnType::Json => {
                let json = serde_json::to_string(val).unwrap_or_default();
                LittleEndian::write_u32(&mut out[offset..], json.len() as u32);
                out[offset + size_of::<u32>()..offset + size_of::<u32>() + json.len()]
                    .copy_from_slice(json.as_bytes());
            }
            ColumnType::Binary => {
                let s = val.as_str().unwrap_or("");
                LittleEndian::write_u32(&mut out[offset..], s.len() as u32);
                out[offset + size_of::<u32>()..offset + size_of::<u32>() + s.len()]
                    .copy_from_slice(s.as_bytes());
            }
            _ => unreachable!(),
        }
    }
    out
}

#[derive(Clone, PartialEq, Debug)]
pub enum AttributeIndexEntry {
    Bool { index: u16, val: bool },
    Int { index: u16, val: i32 },
    UInt { index: u16, val: u32 },
    Long { index: u16, val: i64 },
    ULong { index: u16, val: u64 },
    Float { index: u16, val: f32 },
    Double { index: u16, val: f64 },
    String { index: u16, val: String },
    DateTime { index: u16, val: DateTime<Utc> },
    Short { index: u16, val: i16 },
    UShort { index: u16, val: u16 },
    Byte { index: u16, val: u8 },
    UByte { index: u16, val: u8 },
    Json { index: u16, val: String },
    Binary { index: u16, val: String },
}

pub fn cityfeature_to_index_entries(
    cityfeature: &CityJSONFeature,
    schema: &AttributeSchema,
    indexing_attr: &[String],
) -> Vec<AttributeIndexEntry> {
    let mut index_entries = Vec::new();
    // Iterate in id order -- the entry order reaches the B+tree payload lists
    // for duplicate keys, so it is kept independent of the order the feature
    // lists its City Objects in, as the C++ writer does.
    let mut object_ids: Vec<_> = cityfeature.city_objects.keys().collect();
    object_ids.sort_unstable();
    for object in object_ids
        .into_iter()
        .filter_map(|id| cityfeature.city_objects.get(id))
    {
        if let Some(attr) = &object.attributes {
            let attr_index_entries = attribute_to_index_entries(attr, schema, indexing_attr);
            index_entries.extend(attr_index_entries);
        }
    }

    index_entries
}

/// One index entry per City Object of `cityfeature`, keyed by the object's
/// id, for the id column at `index`. In id order, for the reason given in
/// [`cityfeature_to_index_entries`].
pub(super) fn cityfeature_to_id_index_entries(
    cityfeature: &CityJSONFeature,
    index: u16,
) -> impl Iterator<Item = AttributeIndexEntry> + '_ {
    let mut object_ids: Vec<_> = cityfeature.city_objects.keys().collect();
    object_ids.sort_unstable();
    object_ids
        .into_iter()
        .map(move |id| AttributeIndexEntry::String {
            index,
            val: id.clone(),
        })
}

// this attr should be a json object with attribute name as key and attribute value as value
pub fn attribute_to_index_entries(
    map: &serde_json::Map<String, Value>,
    schema: &AttributeSchema,
    indexing_attr: &[String],
) -> Vec<AttributeIndexEntry> {
    let mut index_entries = Vec::new();
    for attr in indexing_attr {
        let val: &Value = match map.get(attr) {
            Some(val) => val,
            None => {
                // Never `println!`: library diagnostics on stdout corrupt
                // `fcb_cli ser <input> -`, which writes the binary there.
                debug!("feature is missing indexed attribute {attr}");
                continue;
            }
        };

        let index_coltype = schema.get(attr);
        if let Some((index, coltype)) = index_coltype {
            match *coltype {
                ColumnType::Bool => {
                    let b = val.as_bool().unwrap_or(false);
                    index_entries.push(AttributeIndexEntry::Bool {
                        index: *index,
                        val: b,
                    });
                }
                ColumnType::Int => {
                    let i = val.as_i64().unwrap_or(0);
                    index_entries.push(AttributeIndexEntry::Int {
                        index: *index,
                        val: i as i32,
                    });
                }
                ColumnType::UInt => {
                    let i = val.as_u64().unwrap_or(0);
                    index_entries.push(AttributeIndexEntry::UInt {
                        index: *index,
                        val: i as u32,
                    });
                }
                ColumnType::Long => {
                    let i = val.as_i64().unwrap_or(0);
                    index_entries.push(AttributeIndexEntry::Long {
                        index: *index,
                        val: i as i64,
                    });
                }
                ColumnType::ULong => {
                    let i = val.as_u64().unwrap_or(0);
                    index_entries.push(AttributeIndexEntry::ULong {
                        index: *index,
                        val: i as u64,
                    });
                }
                ColumnType::Float => {
                    let f = val.as_f64().unwrap_or(0.0);
                    index_entries.push(AttributeIndexEntry::Float {
                        index: *index,
                        val: f as f32,
                    });
                }
                ColumnType::Double => {
                    let f = val.as_f64().unwrap_or(0.0);
                    index_entries.push(AttributeIndexEntry::Double {
                        index: *index,
                        val: f,
                    });
                }
                ColumnType::String => {
                    index_entries.push(AttributeIndexEntry::String {
                        index: *index,
                        val: val.as_str().unwrap_or("").to_string(),
                    });
                }
                ColumnType::DateTime => {
                    let dt = match chrono::DateTime::parse_from_rfc3339(val.as_str().unwrap_or(""))
                    {
                        Ok(dt) => dt.to_utc(),
                        Err(e) => {
                            warn!("failed to parse DateTime for {attr}, defaulting to epoch: {e}");
                            // Choose whether to skip, default, or handle differently
                            // For example, default to 1970-01-01:
                            DateTime::<Utc>::from_timestamp(0, 0).unwrap()
                        }
                    };
                    index_entries.push(AttributeIndexEntry::DateTime {
                        index: *index,
                        val: dt,
                    });
                }
                _ => {
                    //Byte, Ubyte,
                    debug!("attribute {attr} is not supported for indexing");
                }
            }
        }
    }

    index_entries
}

#[cfg(test)]
mod tests {
    use crate::{
        deserializer::decode_attributes,
        root_as_city_feature, root_as_header,
        serializer::{to_columns, to_fcb_attribute},
        CityFeature, CityFeatureArgs, CityObject, CityObjectArgs, Header, HeaderArgs,
    };

    use super::*;

    use anyhow::Result;
    use flatbuffers::FlatBufferBuilder;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    #[test]
    fn test_add_attributes() -> Result<()> {
        let json_data = json!({
            "attributes": {
                "int": -10,
                "uint": 5,
                "bool": true,
                "float": 1.0,
                "string": "hoge",
                "array": [1, 2, 3],
                "json": {
                    "hoge": "fuga"
                },
                "null": null
            }
        });

        let mut attr_schema: AttributeSchema = AttributeSchema::new();

        attr_schema.add_attributes(json_data["attributes"].as_object().unwrap());

        // Check if the schema contains the expected keys and types
        assert_eq!(attr_schema.get("int").unwrap().1, ColumnType::Long);
        assert_eq!(attr_schema.get("uint").unwrap().1, ColumnType::ULong);
        assert_eq!(attr_schema.get("bool").unwrap().1, ColumnType::Bool);
        assert_eq!(attr_schema.get("float").unwrap().1, ColumnType::Double);
        assert_eq!(attr_schema.get("string").unwrap().1, ColumnType::String);
        assert_eq!(attr_schema.get("array").unwrap().1, ColumnType::Json); //TODO: check if this is correct
        assert_eq!(attr_schema.get("json").unwrap().1, ColumnType::Json);

        Ok(())
    }

    #[test]
    fn add_attributes_keeping_nulls_gives_a_null_a_json_column() {
        let attrs = json!({"name": "x", "note": null});
        let attrs = attrs.as_object().unwrap();

        let mut shared = AttributeSchema::new();
        shared.add_attributes(attrs);
        assert_eq!(shared.get("note"), None);

        let mut own = AttributeSchema::new();
        own.add_attributes_keeping_nulls(attrs);
        assert_eq!(own.get("name"), Some(&(0, ColumnType::String)));
        assert_eq!(own.get("note"), Some(&(1, ColumnType::Json)));
    }

    #[test]
    fn a_null_is_encoded_only_in_a_json_column() {
        let attrs = json!({"a": null, "b": null});
        let attrs = attrs.as_object().unwrap();
        let mut schema = AttributeSchema::new();
        schema.insert("a".to_string(), (0, ColumnType::Json));
        schema.insert("b".to_string(), (1, ColumnType::String));

        let encoded = encode_attributes_with_schema(attrs, &schema);

        // Column 0, then the u32 length 4, then the text `null`. Column 1
        // cannot hold a null and is not written.
        assert_eq!(encoded, [&[0u8, 0, 4, 0, 0, 0][..], b"null"].concat());
    }

    #[test]
    fn test_attribute_serialization() -> Result<()> {
        let test_cases = vec![
            // Case 1: Same schema
            (
                json!({
                        "int": -10,
                        "uint": 5,
                        "bool": true,
                        "float": 1.0,
                        "string": "hoge",
                        "array": [1, 2, 3],
                        "json": {
                            "hoge": "fuga"
                        }
                }),
                json!({
                        "int": -10,
                        "uint": 5,
                            "bool": true,
                        "float": 1.0,
                        "string": "hoge",
                        "array": [1, 2, 3],
                        "json": {
                            "hoge": "fuga"
                    },
                }),
                json!({
                    "attributes": {
                        "int": -10,
                        "uint": 5,
                        "bool": true,
                        "float": 1.0,
                        "string": "hoge",
                        "array": [1, 2, 3],
                        "json": {
                            "hoge": "fuga"
                        }
                    }
                }),
                "same schema",
            ),
            // Case 2: JSON with null value
            (
                json!({
                            "int": -10,
                        "uint": 5,
                        "bool": true,
                        "float": 1.0,
                        "string": "hoge",
                        "array": [1, 2, 3],
                        "json": {
                            "hoge": "fuga"
                        },
                        "exception": null
                }),
                json!({
                            "int": -10,
                        "uint": 5,
                        "bool": true,
                        "float": 1.0,
                        "string": "hoge",
                        "array": [1, 2, 3],
                        "json": {
                            "hoge": "fuga"
                        },
                        "exception": null
                }),
                json!({
                    "attributes": {
                        "int": -10,
                        "uint": 5,
                        "bool": true,
                        "float": 1.0,
                        "string": "hoge",
                        "array": [1, 2, 3],
                        "json": {
                            "hoge": "fuga"
                        },
                        "exception": 1000
                    }
                }),
                "JSON with null value",
            ),
            // Case 3: JSON is empty
            (
                json!({}),
                json!({}),
                json!({
                    "attributes": {
                        "int": -10,
                        "uint": 5,
                        "bool": true,
                        "float": 1.0,
                        "string": "hoge",
                        "array": [1, 2, 3],
                        "json": {
                            "hoge": "fuga"
                        },
                        "exception": 1000
                    }
                }),
                "JSON is empty",
            ),
        ];

        for (input, expected, schema, test_name) in test_cases {
            println!("Testing case: {test_name}");

            let attrs = &input;
            let attr_schema = &schema["attributes"];

            // Create and encode with schema
            let mut fbb = FlatBufferBuilder::new();
            let mut common_schema = AttributeSchema::new();
            common_schema.add_attributes(attr_schema.as_object().unwrap());

            let columns = to_columns(&mut fbb, &common_schema);
            let header = {
                let version = fbb.create_string("1.0.0");
                Header::create(
                    &mut fbb,
                    &HeaderArgs {
                        version: Some(version),
                        columns: Some(columns),
                        ..Default::default()
                    },
                )
            };
            fbb.finish(header, None);

            // Decode and verify
            let finished_data = fbb.finished_data();
            let header_buf = root_as_header(finished_data).unwrap();

            let mut fbb = FlatBufferBuilder::new();
            let feature = {
                let (attr_buf, own_schema) =
                    to_fcb_attribute(&mut fbb, attrs.as_object().unwrap(), &common_schema);
                let own_columns = own_schema.map(|schema| to_columns(&mut fbb, &schema));
                let city_object = {
                    let id = fbb.create_string("test");
                    CityObject::create(
                        &mut fbb,
                        &CityObjectArgs {
                            id: Some(id),
                            attributes: Some(attr_buf),
                            columns: own_columns,
                            ..Default::default()
                        },
                    )
                };
                let objects = fbb.create_vector(&[city_object]);
                let cf_id = fbb.create_string("test_feature");
                CityFeature::create(
                    &mut fbb,
                    &CityFeatureArgs {
                        id: Some(cf_id),
                        objects: Some(objects),
                        ..Default::default()
                    },
                )
            };

            fbb.finish(feature, None);

            let finished_data = fbb.finished_data();
            let feature_buf = root_as_city_feature(finished_data).unwrap();
            let object = feature_buf.objects().unwrap().get(0);
            let attributes = object.attributes().unwrap();
            // An object's own columns, when it has them, override the
            // header's.
            let columns = object
                .columns()
                .unwrap_or_else(|| header_buf.columns().unwrap());

            let decoded = decode_attributes(&columns, attributes);

            assert_eq!(
                expected, decoded,
                "decoded data should match original for {}",
                test_name
            );
        }

        Ok(())
    }
}
