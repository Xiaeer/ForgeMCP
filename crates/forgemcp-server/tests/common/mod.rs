use forgemcp_protocol::load_tool_catalog;
use serde_json::Value;

pub fn validate_structured_output(name: &str, response: &Value) -> Result<(), String> {
    let Some(structured) = response.pointer("/result/structuredContent") else {
        return Ok(());
    };
    let catalog = load_tool_catalog().map_err(|error| error.to_string())?;
    let output_schema = catalog
        .tools
        .get(name)
        .and_then(|tool| tool.output_schema.as_ref())
        .ok_or_else(|| format!("{name} has no outputSchema"))?;
    jsonschema::draft202012::validate(output_schema, structured)
        .map_err(|error| format!("{name} returned structuredContent outside outputSchema: {error}"))
}
