//! Read user-supplied Engineering Data MatML. Resolve document-local IDs, never column order.
use std::collections::{BTreeMap, BTreeSet};

use fieldcraft_io::roots::Access;
use fieldcraft_model::materials::{Directional, Elastic, Material, Plastic, Strength, Thermal};
use fieldcraft_model::units::{Quantity as Q, Unit};
use fieldcraft_model::{TemperatureDependent, TemperatureTable};
use roxmltree::{Document, Node, ParsingOptions};
use serde_json::{Value, json};

use crate::{CommandKind, CommandSpec, EngineError, Result, Session};

pub const IMPORT: CommandSpec = CommandSpec {
    id: "model.material.import_ansys",
    label: "Import Ansys XML",
    params: r#"{"path":"EngineeringData.xml","material"?: "exact source name","name"?: "new name","allow_partial"?: false} — import all or one material. Review omitted properties before allowing a partial import. Existing names are never replaced."#,
    form: Some(super::forms::ANSYS_XML),
    kind: CommandKind::Model,
    requires: &[],
    run: import,
};

type N<'a> = Node<'a, 'a>;

fn bad(message: impl Into<String>) -> EngineError {
    EngineError::Params(message.into())
}

fn child<'a>(n: N<'a>, tag: &str) -> Result<N<'a>> {
    let mut found = n.children().filter(|x| x.has_tag_name(tag));
    let first = found.next().ok_or_else(|| bad(format!("Missing {tag} in {}", n.tag_name().name())))?;
    if found.next().is_some() {
        return Err(bad(format!("Duplicate {tag}")));
    }
    Ok(first)
}

fn name<'a>(n: N<'a>) -> Result<&'a str> {
    child(n, "Name")?.text().map(str::trim).filter(|x| !x.is_empty() && x.len() <= 1024).ok_or_else(|| bad("Invalid XML name"))
}

fn qualifier<'a>(n: N<'a>, key: &str) -> Option<&'a str> {
    n.children().find(|x| x.has_tag_name("Qualifier") && x.attribute("name") == Some(key)).and_then(|x| x.text()).map(str::trim)
}

fn units(detail: N<'_>) -> Result<String> {
    if detail.children().any(|x| x.has_tag_name("Unitless")) {
        return Ok(String::new());
    }
    let mut parts = Vec::new();
    for u in child(detail, "Units")?.children().filter(|n| n.has_tag_name("Unit")) {
        let base = name(u)?;
        parts.push(match u.attribute("power") {
            Some(p) => format!("{base}^{p}"),
            None => base.to_owned(),
        });
    }
    Ok(parts.join(" "))
}

#[derive(Default)]
struct Values<'a>(BTreeMap<&'a str, (N<'a>, N<'a>)>);

impl Values<'_> {
    fn series(&self, key: &str, quantity: Q) -> Result<Vec<f64>> {
        let &(param, detail) = self.0.get(key).ok_or_else(|| bad(format!("Missing {key}")))?;
        let data = child(param, "Data")?.text().unwrap_or_default();
        let count = data.split(',').count();
        if count > fieldcraft_model::curves::MAX_POINTS {
            return Err(bad(format!("{key} exceeds the table limit")));
        }
        let unit = match qualifier(param, "Units").filter(|s| !s.is_empty()) {
            Some(u) => u.to_owned(),
            // Project XML can omit Unitless entirely for a dimensionless parameter.
            None if quantity == Q::Dimensionless && !detail.children().any(|x| x.has_tag_name("Units")) => String::new(),
            None => units(detail)?,
        };
        let mut labels = unit.split(',');
        let first = labels.next().unwrap_or_default();
        let repeated = unit.contains(',');
        if repeated && unit.split(',').count() != count {
            return Err(bad(format!("Mismatched units for {key}")));
        }
        let mut values = Vec::with_capacity(count);
        for (i, token) in data.split(',').enumerate() {
            let value = token.trim().parse::<f64>().ok().filter(|v| v.is_finite()).ok_or_else(|| bad(format!("Invalid {key} value")))?;
            let label = if i == 0 || !repeated { first } else { labels.next().unwrap_or_default() }.trim();
            if label.is_empty() && quantity == Q::Dimensionless {
                values.push(value);
                continue;
            }
            if label.is_empty() || label.len() > 128 {
                return Err(bad(format!("Invalid or missing units for {key}")));
            }
            let symbol = label
                .split_whitespace()
                .map(|u| match u {
                    "C" => "°C",
                    "C^-1" => "K^-1",
                    other => other,
                })
                .collect::<Vec<_>>()
                .join("*");
            let si = Unit::parse(&symbol).and_then(|u| quantity.to_si(value, &u)).map_err(|e| bad(format!("{key} [{label}]: {e}")))?;
            values.push(si);
        }
        Ok(values)
    }

    fn get(&self, key: &str, q: Q) -> Result<f64> {
        match self.series(key, q)?.as_slice() {
            [value] => Ok(*value),
            _ => Err(bad(format!("A table for {key} is unsupported"))),
        }
    }

    fn curve(&self, key: &str, q: Q, dest: &mut Option<TemperatureTable>) -> Result<f64> {
        let values = self.series(key, q)?;
        if let [value] = values.as_slice() {
            return Ok(*value);
        }
        let temperatures = self.series("Temperature", Q::Temperature)?;
        if temperatures.len() != values.len() {
            return Err(bad(format!("Mismatched temperature rows for {key}")));
        }
        let table = TemperatureTable(temperatures.into_iter().zip(values).map(|(t, v)| [t, v]).collect());
        table.validate(key)?;
        let value = table.value(fieldcraft_model::units::CELSIUS_ZERO + 20.0);
        *dest = Some(table);
        Ok(value)
    }

    fn elastic(&self) -> Result<Elastic> {
        let e = "Young's Modulus";
        let nu = "Poisson's Ratio";
        if self.0.contains_key(e) {
            return Ok(Elastic::Isotropic { young: self.get(e, Q::Pressure)?, poisson: self.get(nu, Q::Dimensionless)? });
        }
        let young = |a| self.get(&format!("{e} {a} direction"), Q::Pressure);
        let pair = |key: &str, q| -> Result<_> {
            let at = |a| self.get(&format!("{key} {a}"), q);
            Ok([at("XY")?, at("XZ")?, at("YZ")?])
        };
        Ok(Elastic::EngineeringConstants {
            young: [young("X")?, young("Y")?, young("Z")?],
            poisson: pair(nu, Q::Dimensionless)?,
            shear: pair("Shear Modulus", Q::Pressure)?,
        })
    }

    fn directional(&self, key: &str, q: Q) -> Result<Directional> {
        if self.0.contains_key(key) {
            return Ok(Directional::Isotropic(self.get(key, q)?));
        }
        let at = |a| self.get(&format!("{key} {a} direction"), q);
        Ok(Directional::Orthotropic([at("X")?, at("Y")?, at("Z")?]))
    }
}

type Metadata<'a> = BTreeMap<&'a str, N<'a>>;

fn resolve<'a>(meta: &Metadata<'a>, n: N<'a>, attr: &str, tag: &str) -> Result<N<'a>> {
    n.attribute(attr).and_then(|id| meta.get(id)).copied().filter(|x| x.has_tag_name(tag)).ok_or_else(|| bad(format!("Unknown {attr} reference")))
}

fn convert(bulk: N<'_>, meta: &Metadata<'_>, warnings: &mut Vec<String>) -> Result<Material> {
    let mut m = Material::default();
    let mut curves = TemperatureDependent::default();
    let mut seen = BTreeSet::new();
    let (mut conductivity, mut specific_heat, mut expansion, mut reference) = (None, None, None, None);
    let (mut yield_strength, mut ultimate, mut bilinear) = (None, None, None);
    for prop in bulk.children().filter(|n| n.has_tag_name("PropertyData")) {
        let key = name(resolve(meta, prop, "property", "PropertyDetails")?)?;
        if matches!(key, "Color" | "Material Unique Id" | "Appearance") {
            continue;
        }
        let mut v = Values::default();
        for p in prop.children().filter(|n| n.has_tag_name("ParameterValue") && n.attribute("format") != Some("string")) {
            let detail = resolve(meta, p, "parameter", "ParameterDetails")?;
            let k = name(detail)?;
            if v.0.insert(k, (p, detail)).is_some() {
                return Err(bad(format!("Multiple values for {k}")));
            }
        }
        match key {
            "Elasticity" => m.elastic = Some(v.elastic()?),
            "Density" => m.density = Some(v.curve(key, Q::Density, &mut curves.density)?),
            "Thermal Conductivity" if v.0.contains_key(key) => {
                conductivity = Some(Directional::Isotropic(v.curve(key, Q::ThermalConductivity, &mut curves.conductivity)?));
            }
            "Thermal Conductivity" => conductivity = Some(v.directional(key, Q::ThermalConductivity)?),
            "Specific Heat" => specific_heat = Some(v.curve(key, Q::SpecificHeat, &mut curves.specific_heat)?),
            "Coefficient of Thermal Expansion" if qualifier(prop, "Definition") != Some("Instantaneous") => {
                expansion = Some(v.directional(key, Q::ThermalExpansion)?);
            }
            "Zero-Thermal-Strain Reference Temperature" => reference = Some(v.get(key, Q::Temperature)?),
            "Tensile Yield Strength" => yield_strength = Some(v.get(key, Q::Pressure)?),
            "Tensile Ultimate Strength" => ultimate = Some(v.get(key, Q::Pressure)?),
            "Isotropic Hardening" if v.0.contains_key("Tangent Modulus") => {
                bilinear = Some((v.get("Yield Strength", Q::Pressure)?, v.get("Tangent Modulus", Q::Pressure)?));
            }
            _ => {
                warnings.push(format!("{}: omitted {key}", name(bulk)?));
                continue;
            }
        }
        if !seen.insert(key) {
            return Err(bad(format!("Duplicate property {key}")));
        }
    }
    if let Some((yield_stress, tangent)) = bilinear {
        let Some(Elastic::Isotropic { young, .. }) = &m.elastic else {
            return Err(bad("Bilinear hardening needs isotropic elasticity"));
        };
        if tangent < 0.0 || tangent >= *young {
            return Err(bad("Expected 0 <= tangent modulus < Young's modulus"));
        }
        // Total strain = elastic strain + plastic strain, so 1/Et = 1/E + 1/H.
        m.plastic = Some(Plastic::Bilinear { yield_stress, hardening_modulus: tangent / (1.0 - tangent / young), hardening: Default::default() });
    }
    if let Some(yield_strength) = yield_strength {
        m.strength = Some(Strength { yield_strength, ultimate });
    } else if ultimate.is_some() {
        warnings.push(format!("{}: omitted ultimate strength without tensile yield", name(bulk)?));
    }
    if conductivity.is_some() || specific_heat.is_some() || expansion.is_some() {
        if expansion.is_some() && reference.is_none() {
            warnings.push(format!("{}: no zero-strain temperature, using 0 °C", name(bulk)?));
        }
        m.thermal = Some(Thermal {
            conductivity,
            specific_heat,
            expansion,
            reference_temperature: reference.unwrap_or(fieldcraft_model::units::CELSIUS_ZERO),
        });
    }
    if !curves.is_empty() {
        warnings.push(format!("{}: temperature curves retained. Constant properties use 20 °C, clamped to the available range", name(bulk)?));
        m.temperature_dependent = Some(curves);
    }
    m.validate()?;
    Ok(m)
}

fn import(s: &mut Session, p: &Value) -> Result<Value> {
    let path = super::file_param(s, p, "path", Access::Read)?;
    let bytes = super::file::read_file(&path, 32 * 1024 * 1024)?;
    let xml = std::str::from_utf8(&bytes).map_err(|_| bad("Expected UTF-8 Engineering Data XML"))?;
    apply(s, p, xml)
}

fn apply(s: &mut Session, p: &Value, xml: &str) -> Result<Value> {
    if let Some(key) = p.as_object().and_then(|o| o.keys().find(|k| !matches!(k.as_str(), "path" | "material" | "name" | "allow_partial"))) {
        return Err(bad(format!("Unknown import parameter {key}")));
    }
    let selected = super::opt::<&str>(p, "material")?.filter(|x| !x.is_empty());
    let rename = super::opt::<&str>(p, "name")?.filter(|x| !x.is_empty());
    let partial = super::opt::<bool>(p, "allow_partial")?.unwrap_or(false);
    let options = ParsingOptions { nodes_limit: 500_000, allow_dtd: false, ..Default::default() };
    let doc = Document::parse_with_options(xml, options).map_err(|e| bad(e.to_string()))?;
    let root = doc.root_element();
    if !root.has_tag_name("EngineeringData") {
        return Err(bad("Expected EngineeringData root"));
    }
    let data = child(child(root, "Materials")?, "MatML_Doc")?;
    let mut meta = Metadata::new();
    for detail in child(data, "Metadata")?.children().filter(|n| n.is_element()) {
        if let Some(id) = detail.attribute("id")
            && meta.insert(id, detail).is_some()
        {
            return Err(bad("Duplicate metadata ID"));
        }
    }
    let mut warnings = Vec::new();
    let mut pending = Vec::new();
    for entry in data.children().filter(|x| x.has_tag_name("Material")) {
        let bulk = child(entry, "BulkDetails")?;
        let source = name(bulk)?;
        if selected.is_some_and(|x| x != source) {
            continue;
        }
        let m = convert(bulk, &meta, &mut warnings).map_err(|e| bad(format!("{source}: {e}")))?;
        let target = match rename {
            Some(custom) => custom.to_owned(),
            None => fieldcraft_model::suggest_name(source).ok_or_else(|| bad(format!("Give {source} a FieldCraft name")))?,
        };
        pending.push((source, target, m));
        if pending.len() > 4096 || warnings.len() > 4096 {
            return Err(bad("Engineering Data import limit exceeded"));
        }
    }
    if pending.is_empty() {
        return Err(bad("No matching material in Engineering Data"));
    }
    if pending.len() > 1 && (rename.is_some() || selected.is_some()) {
        return Err(bad("Select a unique source material"));
    }
    if !partial && !warnings.is_empty() {
        return Err(bad(format!("Review before enabling partial import: {}", warnings.join(", "))));
    }
    let mut names = BTreeSet::new();
    for (_, target, _) in &pending {
        fieldcraft_model::check_name("material", target)?;
        if s.model.material(target).is_some() || !names.insert(target.as_str()) {
            return Err(bad(format!("Material {target} already exists. Select one source material and give it a new name")));
        }
    }
    let mut report = Vec::new();
    for (source, target, m) in pending {
        report.push(json!({"source": source, "name": target, "material_si": m}));
        s.model.add_material(&target, m)?;
    }
    let summary = format!("Imported {} material(s) with {} warning(s)", report.len(), warnings.len());
    Ok(json!({"summary": summary, "materials": report, "warnings": warnings}))
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<EngineeringData><Materials><MatML_Doc>
    <Material><BulkDetails><Name>A &amp; B</Name>
    <PropertyData property="elastic">
    <ParameterValue parameter="n"><Data>0.321</Data></ParameterValue>
    <ParameterValue parameter="e"><Data>123456</Data><Qualifier name="Units">MPa</Qualifier></ParameterValue>
    </PropertyData></BulkDetails></Material>
    <Metadata><PropertyDetails id="elastic"><Name>Elasticity</Name></PropertyDetails>
    <ParameterDetails id="n"><Name>Poisson's Ratio</Name></ParameterDetails>
    <ParameterDetails id="e"><Name>Young's Modulus</Name><Units><Unit><Name>Pa</Name></Unit></Units></ParameterDetails>
    </Metadata></MatML_Doc></Materials></EngineeringData>"#;

    #[test]
    fn resolves_ids_and_preserves_units() {
        let mut s = Session::default();
        let reply = apply(&mut s, &json!({"material": "A & B", "name": "B"}), XML).unwrap();
        assert_eq!(reply["materials"][0]["material_si"]["elastic"]["young"], 123456000000.0);
        assert!(apply(&mut s, &json!({"name":"B"}), XML).is_err());
    }

    #[test]
    fn multiple_materials_and_conflicts_are_atomic() {
        let extra = r#"<Material><BulkDetails><Name>B</Name><PropertyData property="elastic">
        <ParameterValue parameter="n"><Data>0.3</Data></ParameterValue>
        <ParameterValue parameter="e"><Data>120000000000</Data></ParameterValue>
        </PropertyData></BulkDetails></Material><Metadata>"#;
        let xml = XML.replace("<Metadata>", extra);
        let mut s = Session::default();
        apply(&mut s, &json!({"material": "B"}), &xml).unwrap();
        assert!(apply(&mut s, &json!({}), &xml).is_err());
        assert!(s.model.material("A___B").is_none());
        let reply = apply(&mut Session::default(), &json!({}), &xml).unwrap();
        assert_eq!(reply["materials"][0]["name"], "A___B");
        assert_eq!(reply["materials"][1]["material_si"]["elastic"]["young"], 120000000000.0);
    }

    #[test]
    fn orthotropic_axes_follow_labels() {
        let mut properties = String::new();
        let mut details = String::new();
        for (i, (key, value, units)) in [
            ("Young's Modulus X direction", 80.0, "GPa"),
            ("Young's Modulus Y direction", 50.0, "GPa"),
            ("Young's Modulus Z direction", 40.0, "GPa"),
            ("Poisson's Ratio XY", 0.21, ""),
            ("Poisson's Ratio YZ", 0.23, ""),
            ("Poisson's Ratio XZ", 0.22, ""),
            ("Shear Modulus XY", 15.0, "GPa"),
            ("Shear Modulus YZ", 13.0, "GPa"),
            ("Shear Modulus XZ", 14.0, "GPa"),
        ]
        .iter()
        .enumerate()
        {
            properties.push_str(&format!(r#"<ParameterValue parameter="p{i}"><Data>{value}</Data></ParameterValue>"#));
            let u = if units.is_empty() { "<Unitless/>".to_string() } else { format!("<Units><Unit><Name>{units}</Name></Unit></Units>") };
            details.push_str(&format!(r#"<ParameterDetails id="p{i}"><Name>{key}</Name>{u}</ParameterDetails>"#));
        }
        let xml = format!(
            r#"<EngineeringData><Materials><MatML_Doc><Material><BulkDetails><Name>O</Name>
            <PropertyData property="p">{properties}</PropertyData></BulkDetails></Material>
            <Metadata><PropertyDetails id="p"><Name>Elasticity</Name></PropertyDetails>{details}</Metadata></MatML_Doc></Materials></EngineeringData>"#
        );
        let reply = apply(&mut Session::default(), &json!({}), &xml).unwrap();
        let e = &reply["materials"][0]["material_si"]["elastic"];
        assert_eq!(e["poisson"], json!([0.21, 0.22, 0.23]));
        assert_eq!(e["shear"], json!([15e9, 14e9, 13e9]));
    }

    #[test]
    fn temperatures_and_mixed_units() {
        let xml = r#"<EngineeringData><Materials><MatML_Doc><Material><BulkDetails><Name>T</Name>
        <PropertyData property="p">
        <ParameterValue parameter="r"><Data>1,900</Data><Qualifier name="Units">g cm^-3,kg m^-3</Qualifier></ParameterValue>
        <ParameterValue parameter="t"><Data>0,40</Data><Qualifier name="Units">C,C</Qualifier></ParameterValue>
        </PropertyData></BulkDetails></Material><Metadata>
        <PropertyDetails id="p"><Name>Density</Name></PropertyDetails>
        <ParameterDetails id="r"><Name>Density</Name></ParameterDetails>
        <ParameterDetails id="t"><Name>Temperature</Name></ParameterDetails>
        </Metadata></MatML_Doc></Materials></EngineeringData>"#;
        let mut s = Session::default();
        assert!(apply(&mut s, &json!({}), xml).is_err());
        let reply = apply(&mut s, &json!({"allow_partial": true}), xml).unwrap();
        let m = &reply["materials"][0]["material_si"];
        assert_eq!(m["density"], 950.0);
        assert_eq!(m["temperature_dependent"]["density"][1][0], 313.15);
    }

    #[test]
    fn rejects_bad_xml_units_and_tables() {
        for input in [
            XML.replace("MPa", "m"),
            XML.replace("123456", "1,2"),
            XML.replace("123456", "NaN"),
            XML.replace("parameter=\"n\"", "parameter=\"missing\""),
            "<!DOCTYPE x><x/>".to_string(),
        ] {
            assert!(apply(&mut Session::default(), &json!({}), &input).is_err());
        }
    }
}
