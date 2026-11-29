//! Integration test: lossless wire round trip on a hand-written fixture of Langflow shapes.

use weftra_core::handle::{self, HandleStyle};
use weftra_core::wire::{FlowDoc, Maybe};
use serde_json::Value;

const EDGE_CASES: &str = include_str!("fixtures/wire_edge_cases.json");

#[test]
fn edge_case_fixture_round_trips_losslessly() {
    let original: Value = serde_json::from_str(EDGE_CASES).unwrap();
    let doc = FlowDoc::from_value(original.clone()).unwrap();
    assert_eq!(doc.to_value(), original);
    // explicit nulls survive
    assert_eq!(doc.endpoint_name, Maybe::Null);
    assert_eq!(doc.description, Maybe::Null);
    let loop_node = &doc.data.nodes[0];
    let out = &loop_node.data.frontend().outputs()[0];
    assert_eq!(out.hidden, Maybe::Null);
    assert_eq!(out.required_inputs, Maybe::Null);
    assert!(out.is_loop_output());
    let mn = loop_node.data.frontend().field("maybe_null").unwrap();
    assert_eq!(mn.value, Maybe::Null);
    assert_eq!(mn.input_types, Maybe::Null);
    // text round trip too
    let again = FlowDoc::from_json_str(&serde_json::to_string(&doc).unwrap()).unwrap();
    assert_eq!(again, doc);
}

#[test]
fn edge_resolution_covers_data_strings_loop_and_legacy() {
    let doc = FlowDoc::from_json_str(EDGE_CASES).unwrap();
    let e = &doc.data.edges;
    let r0 = e[0].resolve().unwrap();
    assert!(!r0.legacy && !r0.target.is_loop());
    assert_eq!(r0.target.param(), "input_data");
    let r1 = e[1].resolve().unwrap();
    assert!(r1.target.is_loop());
    assert_eq!(r1.target.param(), "item");
    assert_eq!(r1.target.accepted_types().unwrap(), ["Data", "Message"]);
    // no data: strings decode (compact form)
    let r2 = e[2].resolve().unwrap();
    assert_eq!(r2.source.name_str(), "done");
    assert_eq!(r2.target.param(), "input_data");
    // legacy pipe form
    let r3 = e[3].resolve().unwrap();
    assert!(r3.legacy);
    assert_eq!(r3.target.param(), "data");
}

#[test]
fn handle_codec_round_trips_both_spacings() {
    let doc = FlowDoc::from_json_str(EDGE_CASES).unwrap();
    let e0 = &doc.data.edges[0];
    let r = e0.resolve().unwrap();
    let spaced = handle::encode_source_handle(&r.source, HandleStyle::Spaced);
    let compact = handle::encode_source_handle(&r.source, HandleStyle::Compact);
    assert_eq!(Some(spaced.as_str()), e0.source_handle.as_str());
    assert!(e0.id.as_str().unwrap().contains(&compact));
    assert_eq!(handle::decode_source_handle(&spaced).unwrap(), handle::decode_source_handle(&compact).unwrap());
    let t_spaced = handle::encode_target_handle(&r.target, HandleStyle::Spaced);
    assert_eq!(Some(t_spaced.as_str()), e0.target_handle.as_str());
    // canonical id equals the stored id
    let id = handle::edge_id(handle::EDGE_PREFIX_XY, &e0.source, &r.source, &e0.target, &r.target);
    assert_eq!(Some(id.as_str()), e0.id.as_str());
}
