//! `#[serde(deserialize_with = "...")]` changes how the field actually deserializes in a way
//! the schema can't reflect — rejected rather than emitting a schema that quietly disagrees
//! with the real deserializer.
use onrush_mcp::ArgSchema;

#[derive(ArgSchema)]
struct Weird {
    #[serde(deserialize_with = "parse_it")]
    value: String,
}

fn parse_it() {}

fn main() {}
