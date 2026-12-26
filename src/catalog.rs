//! Build self-contained JSON Schemas from an introspected interface.
use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use jsonschema::Validator;
use serde_json::{Map, Value, json};
use zlink_idl::{Comment, CustomType, EnumVariant, Field, Interface, Type};

pub type Catalog = BTreeMap<String, Tool>;

pub struct Tool {
    pub descriptor: Value,
    pub input: Validator,
    pub output: Validator,
}

pub fn add_interface(catalog: &mut Catalog, name: &str, idl: &str, allow: &[String]) -> Result<()> {
    let interface = Interface::try_from(idl)?;
    ensure!(interface.name().as_str() == name, "IDL names a different interface");
    for method in interface.methods() {
        let full = format!("{name}.{}", method.name());
        if !allow.is_empty() && !allow.contains(&full) {
            continue;
        }
        ensure!(!catalog.contains_key(&full), "duplicate method {full}");
        let input = Schema::new(&interface, false).root(method.inputs())?;
        let output = Schema::new(&interface, true).root(method.outputs())?;
        let tool = Tool {
            input: jsonschema::validator_for(&input).context("invalid input schema")?,
            output: jsonschema::validator_for(&output).context("invalid output schema")?,
            descriptor: json!({
                "name":full,
                "description":docs(method.comments()).unwrap_or_else(|| format!("Call {full}")),
                "inputSchema":input,
                "outputSchema":output
            }),
        };
        catalog.insert(full, tool);
    }
    Ok(())
}

fn docs<'a>(comments: impl Iterator<Item = &'a Comment<'a>>) -> Option<String> {
    let text = comments.map(|c| c.text().trim()).collect::<Vec<_>>().join("\n");
    (!text.is_empty()).then_some(text)
}

fn describe(mut schema: Value, comment: Option<String>) -> Value {
    if let Some(description) = comment {
        schema["description"] = Value::String(description);
    }
    schema
}

fn enumeration<'a>(variants: impl Iterator<Item = &'a EnumVariant<'a>>) -> Value {
    let values: Vec<_> = variants.map(|v| v.name().as_str()).collect();
    json!({"type":"string", "enum":values})
}

struct Schema<'a> {
    interface: &'a Interface<'a>,
    defs: Map<String, Value>,
    // A service can gain result fields without breaking existing clients.
    open: bool,
}

impl<'a> Schema<'a> {
    fn new(interface: &'a Interface<'a>, open: bool) -> Self {
        Self {
            interface,
            defs: Map::new(),
            open,
        }
    }

    fn root(mut self, fields: impl Iterator<Item = &'a Field<'a>>) -> Result<Value> {
        let mut root = self.record(fields)?;
        if !self.defs.is_empty() {
            root["$defs"] = Value::Object(self.defs);
        }
        Ok(root)
    }

    fn record(&mut self, fields: impl Iterator<Item = &'a Field<'a>>) -> Result<Value> {
        let mut properties = Map::new();
        let mut required = Vec::new();
        for field in fields {
            let name = field.name().as_str();
            if !matches!(field.ty(), Type::Optional(_)) {
                required.push(name);
            }
            let property = describe(self.field(field.ty())?, docs(field.comments()));
            ensure!(properties.insert(name.into(), property).is_none(), "duplicate field {name}");
        }
        Ok(json!({"type":"object", "properties":properties, "required":required, "additionalProperties":self.open}))
    }

    fn field(&mut self, ty: &'a Type<'a>) -> Result<Value> {
        Ok(match ty {
            Type::Bool => json!({"type":"boolean"}),
            Type::Int => json!({"type":"integer"}),
            Type::Float => json!({"type":"number"}),
            Type::String => json!({"type":"string"}),
            Type::ForeignObject => json!({"type":"object"}),
            Type::Any => json!({"not":{"type":"null"}}),
            Type::Array(t) => json!({"type":"array","items":self.field(t)?}),
            Type::Map(t) => json!({"type":"object","additionalProperties":self.field(t)?}),
            Type::Optional(t) => json!({"anyOf":[self.field(t)?,{"type":"null"}]}),
            Type::Enum(variants) => enumeration(variants.iter()),
            Type::Object(fields) => self.record(fields.iter())?,
            Type::Custom(name) => {
                let key = name.as_str();
                if !self.defs.contains_key(key) {
                    // Mark before descending: even recursive records use a finite schema.
                    self.defs.insert(key.into(), Value::Null);
                    let definition = self
                        .interface
                        .custom_types()
                        .find(|t| t.name() == name)
                        .with_context(|| format!("unknown type {key}"))?;
                    let schema = match definition {
                        CustomType::Object(t) => describe(self.record(t.fields())?, docs(t.comments())),
                        CustomType::Enum(t) => describe(enumeration(t.variants()), docs(t.comments())),
                    };
                    self.defs.insert(key.into(), schema);
                }
                json!({"$ref":format!("#/$defs/{key}")})
            }
        })
    }
}
