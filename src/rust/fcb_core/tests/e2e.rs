//! Whole-file round trips: a CityJSONSeq fixture is written with `FcbWriter`,
//! read back with `FcbReader`, and compared with the input as whole values,
//! not member by member, so a change anywhere in a feature fails the test.

use anyhow::Result;
use cjseq::{CityJSON, CityJSONFeature};
use fcb_core::{
    attribute::{AttributeSchema, AttributeSchemaMethods},
    deserializer,
    header_writer::HeaderWriterOptions,
    read_cityjson_from_reader, CJType, CJTypeKind, FcbReader, FcbWriter,
};
use pretty_assertions::assert_eq;
use std::{
    fs::File,
    io::{BufReader, Cursor, Read},
    path::PathBuf,
};

/// A fixture, and what came back from writing it to FCB and reading it again.
struct RoundTrip {
    header: CityJSON,
    features: Vec<CityJSONFeature>,
    decoded_header: CityJSON,
    decoded_features: Vec<CityJSONFeature>,
}

fn roundtrip(fixture: &str) -> Result<RoundTrip> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join(fixture);
    roundtrip_seq(BufReader::new(File::open(path)?))
}

fn roundtrip_seq<R: Read>(input: BufReader<R>) -> Result<RoundTrip> {
    let seq = match read_cityjson_from_reader(input, CJTypeKind::Seq)? {
        CJType::Seq(seq) => seq,
        _ => panic!("expected CityJSONSeq"),
    };

    // City Object attributes go in the attribute schema; a semantic surface's
    // extra members go in a schema of their own, or the writer has no column
    // to put them in.
    let mut attr_schema = AttributeSchema::new();
    let mut semantic_attr_schema = AttributeSchema::new();
    let templates = seq.cj.geometry_templates.iter().flat_map(|t| &t.templates);
    let objects = seq.features.iter().flat_map(|f| f.city_objects.values());
    for co in objects.clone() {
        if let Some(attributes) = &co.attributes {
            attr_schema.add_attributes(attributes);
        }
    }
    let geometries = objects.flat_map(|co| co.geometry.iter().flatten());
    for geometry in geometries.chain(templates) {
        for surface in geometry.surfaces().unwrap_or_default() {
            semantic_attr_schema.add_attributes(&surface.other);
        }
    }

    let mut buf = Vec::new();
    let mut fcb = FcbWriter::new(
        seq.cj.clone(),
        Some(HeaderWriterOptions {
            write_index: false,
            feature_count: seq.features.len() as u64,
            index_node_size: 16,
            attribute_indices: None,
            geographical_extent: None,
            id_index: None,
        }),
        Some(attr_schema),
        Some(semantic_attr_schema),
    )?;
    for feature in &seq.features {
        fcb.add_feature(feature)?;
    }
    fcb.write(&mut buf)?;

    let mut reader = FcbReader::open(Cursor::new(buf))?.select_all()?;
    let decoded_header = deserializer::to_cj_metadata(&reader.header())?;
    let mut decoded_features = Vec::new();
    while let Some(feature) = reader.next()? {
        decoded_features.push(feature.cur_cj_feature()?);
    }

    Ok(RoundTrip {
        header: seq.cj,
        features: seq.features,
        decoded_header,
        decoded_features,
    })
}

/// 3DBAG buildings: attributes, three LoDs of Solids, semantic surfaces
/// with extra members, parents and children.
#[test]
fn a_3dbag_tile_roundtrips() -> Result<()> {
    let rt = roundtrip("small.city.jsonl")?;

    assert_eq!(rt.decoded_features, rt.features);

    // The header has a field per metadata member the schema names, and
    // nowhere for the ones it does not.
    let mut header = rt.header;
    if let Some(metadata) = header.metadata.as_mut() {
        metadata.other.clear();
    }
    assert_eq!(rt.decoded_header.metadata, header.metadata);
    assert_eq!(rt.decoded_header.version, header.version);
    assert_eq!(rt.decoded_header.transform, header.transform);
    Ok(())
}

/// Geometry templates in the header, with their appearance, and the
/// GeometryInstances that place them.
#[test]
fn geometry_templates_and_instances_roundtrip() -> Result<()> {
    let rt = roundtrip("geom_temp.city.jsonl")?;

    assert!(rt.header.geometry_templates.is_some());
    assert_eq!(
        rt.decoded_header.geometry_templates,
        rt.header.geometry_templates
    );
    assert_eq!(rt.decoded_header.appearance, rt.header.appearance);
    assert_eq!(rt.decoded_features, rt.features);
    Ok(())
}

/// The Noise Extension: the `extensions` member, `+`-prefixed City Object
/// and semantic surface types, and `+`-prefixed attributes.
#[test]
fn an_extension_roundtrips() -> Result<()> {
    let rt = roundtrip("noise_extension.city.jsonl")?;

    assert!(rt.header.extensions.is_some());
    assert_eq!(rt.decoded_header.extensions, rt.header.extensions);
    assert_eq!(rt.decoded_features, rt.features);
    Ok(())
}

/// A `null` attribute is kept, not dropped (issue #89). The CityJSON
/// specification allows `null` as an attribute value, and `"note": null`
/// is not the same as no `note` member. The second feature has the same
/// members with values, so the shared schema has a typed column for each
/// of them, and the first feature must store its nulls in columns of its
/// own.
#[test]
fn null_attributes_roundtrip() -> Result<()> {
    let input = concat!(
        r#"{"type":"CityJSON","version":"2.0","transform":{"scale":[0.001,0.001,0.001],"translate":[0.0,0.0,0.0]},"CityObjects":{},"vertices":[]}"#,
        "\n",
        r#"{"type":"CityJSONFeature","id":"b1","CityObjects":{"b1":{"type":"Building","attributes":{"name":"x","note":null,"height":null,"tags":null},"address":[{"LocalityName":"Delft","unit":null}],"geometry":[{"type":"MultiSurface","lod":"1","boundaries":[[[0,1,2]]]}]}},"vertices":[[0,0,0],[1000,0,0],[0,1000,0]]}"#,
        "\n",
        r#"{"type":"CityJSONFeature","id":"b2","CityObjects":{"b2":{"type":"Building","attributes":{"name":"y","note":"z","height":12.5,"tags":["a"]},"geometry":[{"type":"MultiSurface","lod":"1","boundaries":[[[0,1,2]]]}]}},"vertices":[[0,0,0],[1000,0,0],[0,1000,0]]}"#,
        "\n",
    );
    let rt = roundtrip_seq(BufReader::new(Cursor::new(input)))?;

    let b1 = rt
        .decoded_features
        .iter()
        .find(|f| f.id == "b1")
        .expect("feature b1 is read back");
    let attributes = b1.city_objects["b1"]
        .attributes
        .as_ref()
        .expect("b1 has attributes");
    assert_eq!(attributes.get("note"), Some(&serde_json::Value::Null));
    assert_eq!(attributes.get("height"), Some(&serde_json::Value::Null));
    assert_eq!(attributes.get("tags"), Some(&serde_json::Value::Null));

    assert_eq!(rt.decoded_features, rt.features);
    Ok(())
}
