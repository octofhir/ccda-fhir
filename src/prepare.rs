//! What happens around the maps: narrative references and markup, document Bundles, references.

use std::collections::{HashMap, HashSet};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use fml_engine::IdGenerator;
use serde_json::{Map, Value, json};

use crate::Error;
use crate::narrative;
use crate::report::{Loss, Stage};

/// Gives every `ED` that only refers to the narrative (`<reference value="#id"/>`) the text it
/// refers to, as C-CDA on FHIR says such references are resolved (`CodeableConcept.text` is a
/// string). The reference stays.
pub(crate) fn resolve_narrative_references(document: &mut Value) {
    resolve_note_texts(document);
    let narratives = collect_narratives(document);
    resolve_in(document, &narratives);
}

/// The Note Activity template.
const NOTE_ACTIVITY: &str = "2.16.840.1.113883.10.20.22.4.202";

/// A Note Activity whose text refers to the narrative carries that part of the narrative as
/// XHTML (`mediaType` `application/xhtml+xml`): the note's content, which C-CDA on FHIR converts
/// to XHTML for `DocumentReference.content`, markup kept.
fn resolve_note_texts(document: &mut Value) {
    let mut markups: Vec<String> = Vec::new();
    for section in crate::report::sections(document) {
        if let Some(markup) = section["text"].as_str() {
            markups.push(markup.to_owned());
        }
    }
    fn walk(value: &mut Value, markups: &[String]) {
        match value {
            Value::Object(object) => {
                let is_note = object
                    .get("templateId")
                    .and_then(Value::as_array)
                    .is_some_and(|ids| ids.iter().any(|t| t["root"] == NOTE_ACTIVITY));
                if is_note && let Some(text) = object.get_mut("text") {
                    let id = text["reference"]["value"]
                        .as_str()
                        .and_then(|v| v.strip_prefix('#'))
                        .map(str::to_owned);
                    if let Some(id) = id
                        && text.get("mediaType").is_none()
                        && let Some(xhtml) = markups
                            .iter()
                            .find_map(|markup| narrative::xhtml_of_id(markup, &id))
                    {
                        text["mediaType"] = json!("application/xhtml+xml");
                        text["xmlText"] = json!(xhtml);
                    }
                }
                for child in object.values_mut() {
                    walk(child, markups);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|i| walk(i, markups)),
            _ => {}
        }
    }
    walk(document, &markups);
}

/// Every `ID` in every section narrative, with its text.
fn collect_narratives(document: &Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for section in crate::report::sections(document) {
        let Some(markup) = section["text"].as_str() else {
            continue;
        };
        for (id, text) in narrative::texts_by_id(markup) {
            out.entry(id).or_insert(text);
        }
    }
    out
}

fn resolve_in(value: &mut Value, narratives: &HashMap<String, String>) {
    match value {
        Value::Object(object) => {
            let target = object
                .get("reference")
                .and_then(|r| r.get("value"))
                .and_then(Value::as_str)
                .and_then(|v| v.strip_prefix('#'))
                .map(str::to_owned);
            if let Some(id) = target
                && !object.contains_key("xmlText")
                && let Some(text) = narratives.get(&id)
            {
                object.insert("xmlText".to_owned(), Value::String(text.clone()));
            }
            for child in object.values_mut() {
                resolve_in(child, narratives);
            }
        }
        Value::Array(items) => {
            for item in items {
                resolve_in(item, narratives);
            }
        }
        _ => {}
    }
}

/// A Note Activity's text refers to the section narrative (`reference/@value`, required by the
/// template) while its content is inline: the narrative gets a paragraph with that ID and the
/// note's text (the text of markup, plain text as it is; other kinds of content are named).
pub(crate) fn link_note_narratives(document: &mut Value) {
    fn link_section(section: &mut Value) {
        let mut paragraphs = String::new();
        let existing = section["text"].as_str().unwrap_or_default().to_owned();
        for entry in section["entry"].as_array().into_iter().flatten() {
            let act = &entry["act"];
            let is_note = act["templateId"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|t| t["root"] == NOTE_ACTIVITY));
            if !is_note {
                continue;
            }
            let Some(id) = act["text"]["reference"]["value"]
                .as_str()
                .and_then(|v| v.strip_prefix('#'))
            else {
                continue;
            };
            if existing.contains(&format!("ID=\"{id}\"")) {
                continue;
            }
            paragraphs.push_str(&format!(
                "<paragraph ID=\"{id}\">{}</paragraph>",
                narrative::escape(&note_text(&act["text"]))
            ));
        }
        if !paragraphs.is_empty() {
            section["text"] = json!(match existing.rfind("</text>") {
                Some(end) => format!("{}{paragraphs}{}", &existing[..end], &existing[end..]),
                None => format!("<text>{paragraphs}</text>"),
            });
        }
        if let Some(components) = section.get_mut("component").and_then(Value::as_array_mut) {
            for component in components {
                if let Some(nested) = component.get_mut("section") {
                    link_section(nested);
                }
            }
        }
    }
    if let Some(components) = document
        .get_mut("component")
        .and_then(|c| c.get_mut("structuredBody"))
        .and_then(|b| b.get_mut("component"))
        .and_then(Value::as_array_mut)
    {
        for component in components {
            if let Some(s) = component.get_mut("section") {
                link_section(s);
            }
        }
    }
}

/// What a note's inline content says, as text.
fn note_text(text: &Value) -> String {
    let media = text["mediaType"].as_str().unwrap_or("text/plain");
    let raw = text["xmlText"].as_str().unwrap_or_default();
    let content = if text["representation"] == "B64" {
        let compact: String = raw.split_whitespace().collect();
        match STANDARD
            .decode(compact)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
        {
            Some(decoded) => decoded,
            None => return format!("[{media} content]"),
        }
    } else {
        raw.to_owned()
    };
    if media.contains("html") || media.contains("xml") {
        narrative::plain_text(&content).unwrap_or(content)
    } else if media.starts_with("text/plain") {
        content.trim().to_owned()
    } else {
        format!("[{media} content]")
    }
}

/// The extension a map marks a Bundle entry with to say what it could not carry over (group
/// `LeftOut` and `AuthorProvenance` of the participants map): its value is the message, the
/// entry's `target` the resource it is about.
const CONVERSION_LOSS: &str = "http://octofhir.com/ccda-fhir/StructureDefinition/conversion-loss";

/// Beside [`CONVERSION_LOSS`] on a Provenance of an author with no organization: one of the
/// author's ids (`root^extension`, or the root alone).
const CONVERSION_LOSS_AUTHOR_ID: &str =
    "http://octofhir.com/ccda-fhir/StructureDefinition/conversion-loss-author-id";

/// The author ids of the Provenances the maps marked as having no organization.
pub(crate) fn left_out_author_ids(bundle: &Value) -> HashSet<String> {
    bundle["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|e| author_ids(&e["resource"]))
        .collect()
}

fn author_ids(resource: &Value) -> Vec<String> {
    resource["extension"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["url"] == CONVERSION_LOSS_AUTHOR_ID)
        .filter_map(|e| e["valueString"].as_str().map(str::to_owned))
        .collect()
}

/// The representedOrganizations of the participants of a CDA document (assigned authors and
/// entities, devices aside) with one of `keys` as an id, exactly: the same root and extension.
/// A root alone that is an OID names an assigning authority, not someone, and is no key (as in
/// [`merge_by_identifier`]). Each organization once, as written.
pub(crate) fn participant_organizations(
    document: &Value,
    keys: &HashSet<String>,
) -> HashMap<String, Vec<Value>> {
    fn walk(value: &Value, keys: &HashSet<String>, out: &mut HashMap<String, Vec<Value>>) {
        match value {
            Value::Object(object) => {
                if let Some(organization) = object.get("representedOrganization")
                    && object.get("assignedAuthoringDevice").is_none()
                {
                    let ids = match object.get("id") {
                        Some(Value::Array(ids)) => ids.iter().collect(),
                        Some(id) => vec![id],
                        None => Vec::new(),
                    };
                    for id in ids {
                        let Some(key) = participant_key(id) else {
                            continue;
                        };
                        if keys.contains(&key) {
                            let found = out.entry(key).or_default();
                            if !found.contains(organization) {
                                found.push(organization.clone());
                            }
                        }
                    }
                }
                for child in object.values() {
                    walk(child, keys, out);
                }
            }
            Value::Array(items) => items.iter().for_each(|i| walk(i, keys, out)),
            _ => {}
        }
    }
    let mut out = HashMap::new();
    walk(document, keys, &mut out);
    out
}

/// An id as the maps write it (`root^extension`, or the root alone), when it names someone.
fn participant_key(id: &Value) -> Option<String> {
    let root = id["root"].as_str()?;
    match id["extension"].as_str() {
        Some(extension) => Some(format!("{root}^{extension}")),
        None => {
            let oid = root
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
            (!oid).then(|| root.to_owned())
        }
    }
}

/// Settles the entries the maps marked with [`CONVERSION_LOSS`]. A Provenance of an author with
/// no organization acts on behalf of the Organization a participant with one of the author's
/// ids represents (`organizations`, by id): when the ids lead to exactly one, it gets that
/// `onBehalfOf` (a new entry; identical Organizations are merged after) and loses the marks.
/// Every other marked entry is taken out and reported, naming the resource it is about, and a
/// Practitioner only it referred to goes with it.
pub(crate) fn take_conversion_losses(
    bundle: &mut Value,
    organizations: &HashMap<String, Value>,
    ids: &dyn IdGenerator,
) -> Vec<Loss> {
    let Some(entries) = bundle["entry"].as_array_mut() else {
        return Vec::new();
    };
    let kinds: HashMap<String, String> = entries
        .iter()
        .filter_map(|e| {
            Some((
                e["fullUrl"].as_str()?.to_owned(),
                e["resource"]["resourceType"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let mut messages = Vec::new();
    let mut dropped_agents = Vec::new();
    let mut added = Vec::new();
    entries.retain_mut(|entry| {
        let resource = &mut entry["resource"];
        let Some(message) = resource["extension"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|e| e["url"] == CONVERSION_LOSS)
            .and_then(|e| e["valueString"].as_str())
            .map(str::to_owned)
        else {
            return true;
        };
        let who = resource["agent"][0]["who"]["reference"]
            .as_str()
            .map(str::to_owned);
        let mut found: Vec<&Value> = Vec::new();
        for key in author_ids(resource) {
            if let Some(organization) = organizations.get(&key)
                && !found.contains(&organization)
            {
                found.push(organization);
            }
        }
        if let (Some(_), [organization]) = (&who, found.as_slice()) {
            let id = ids.uuid();
            let full_url = format!("urn:uuid:{id}");
            // The id after the resource type, where the maps write it: identical resources then
            // serialise alike once their ids are taken out (deduplicate).
            let mut resource_with_id = Map::new();
            for (key, value) in organization.as_object().into_iter().flatten() {
                resource_with_id.insert(key.clone(), value.clone());
                if key == "resourceType" {
                    resource_with_id.insert("id".to_owned(), json!(id));
                }
            }
            added.push(json!({ "fullUrl": full_url, "resource": resource_with_id }));
            resource["agent"][0]["onBehalfOf"] = json!({ "reference": full_url });
            if let Some(object) = resource.as_object_mut()
                && let Some(Value::Array(extensions)) = object.get_mut("extension")
            {
                extensions.retain(|e| {
                    e["url"] != CONVERSION_LOSS && e["url"] != CONVERSION_LOSS_AUTHOR_ID
                });
                if extensions.is_empty() {
                    object.remove("extension");
                }
            }
            return true;
        }
        let target = resource["target"][0]["reference"]
            .as_str()
            .unwrap_or_default();
        messages.push((target.to_owned(), message));
        dropped_agents.extend(who);
        false
    });
    entries.extend(added);
    // A Practitioner made only for a Provenance that is not kept.
    let mut referenced = HashSet::new();
    for entry in entries.iter() {
        collect_references(&entry["resource"], &mut referenced);
    }
    entries.retain(|entry| {
        !entry["fullUrl"].as_str().is_some_and(|full| {
            dropped_agents.iter().any(|a| a == full)
                && !referenced.contains(full)
                && entry["resource"]["resourceType"] == "Practitioner"
        })
    });
    messages
        .into_iter()
        .map(|(target, message)| {
            let about = match kinds.get(target.as_str()) {
                Some(kind) => format!("{kind} {target}"),
                None => target,
            };
            Loss::new(Stage::Map, "", format!("{about}: {message}"))
        })
        .collect()
}

/// Every `reference` inside a value.
fn collect_references(value: &Value, out: &mut HashSet<String>) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                match child {
                    Value::String(reference) if key == "reference" => {
                        out.insert(reference.clone());
                    }
                    _ => collect_references(child, out),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|i| collect_references(i, out)),
        _ => {}
    }
}

/// Converts the CDA narrative the maps copy into `Narrative.div` to XHTML.
pub(crate) fn narratives_to_xhtml(bundle: &mut Value) -> Vec<Loss> {
    let mut losses = Vec::new();
    walk_divs(bundle, "Bundle", &mut |path, div| {
        if !div.starts_with("<text") {
            return None;
        }
        match narrative::cda_to_xhtml(div) {
            Ok((xhtml, lost)) => {
                losses.extend(
                    lost.into_iter()
                        .map(|l| Loss::new(Stage::Narrative, path, l.message)),
                );
                Some(xhtml)
            }
            Err(message) => {
                losses.push(Loss::new(Stage::Narrative, path, message));
                None
            }
        }
    });
    losses
}

/// Converts the XHTML of Composition sections to CDA narrative, for the maps to copy into
/// `section/text`.
pub(crate) fn narratives_to_cda(bundle: &mut Value) -> Vec<Loss> {
    let mut losses = Vec::new();
    let Some(entries) = bundle["entry"].as_array_mut() else {
        return losses;
    };
    for entry in entries {
        if entry["resource"]["resourceType"] != "Composition" {
            continue;
        }
        walk_divs(&mut entry["resource"], "Composition", &mut |path, div| {
            if !div.trim_start().starts_with("<div") {
                return None;
            }
            match narrative::xhtml_to_cda(div) {
                Ok((cda, lost)) => {
                    losses.extend(
                        lost.into_iter()
                            .map(|l| Loss::new(Stage::Narrative, path, l.message)),
                    );
                    Some(cda)
                }
                Err(message) => {
                    losses.push(Loss::new(Stage::Narrative, path, message));
                    None
                }
            }
        });
    }
    losses
}

/// Calls `convert` with every `div` string; a returned value replaces it.
fn walk_divs(value: &mut Value, path: &str, convert: &mut dyn FnMut(&str, &str) -> Option<String>) {
    match value {
        Value::Object(object) => {
            for (key, child) in object.iter_mut() {
                let child_path = format!("{path}.{key}");
                if key == "div"
                    && let Value::String(div) = child
                {
                    if let Some(converted) = convert(&child_path, div) {
                        *div = converted;
                    }
                    continue;
                }
                walk_divs(child, &child_path, convert);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                walk_divs(item, &format!("{path}[{index}]"), convert);
            }
        }
        _ => {}
    }
}

/// A document Bundle from a Bundle, or from a Composition alone.
pub(crate) fn as_document_bundle(input: &Value) -> Result<Value, Error> {
    match input["resourceType"].as_str() {
        Some("Bundle") => {
            let first = &input["entry"][0]["resource"];
            if first["resourceType"] != "Composition" {
                return Err(Error::new(
                    "the Bundle's first entry must be a Composition (a FHIR document)",
                ));
            }
            Ok(input.clone())
        }
        Some("Composition") => {
            let id = input["id"].as_str().unwrap_or("composition");
            Ok(json!({
                "resourceType": "Bundle",
                "type": "document",
                "entry": [{ "fullUrl": format!("Composition/{id}"), "resource": input }],
            }))
        }
        _ => Err(Error::new("expected a document Bundle or a Composition")),
    }
}

/// Points every reference inside the Bundle at the `fullUrl` of the entry it names, so maps can
/// follow references by comparing them with `fullUrl`: `Patient/1` becomes the entry's
/// `urn:uuid:…` or absolute URL. Entries without a `fullUrl` get `Type/id`.
pub(crate) fn resolve_references(bundle: &mut Value) {
    let mut by_reference: HashMap<String, String> = HashMap::new();
    if let Some(entries) = bundle["entry"].as_array_mut() {
        for entry in entries.iter_mut() {
            let resource = &entry["resource"];
            let local = match (resource["resourceType"].as_str(), resource["id"].as_str()) {
                (Some(kind), Some(id)) => Some(format!("{kind}/{id}")),
                _ => None,
            };
            let full = match entry["fullUrl"].as_str() {
                Some(full) => full.to_owned(),
                None => match &local {
                    Some(local) => {
                        entry["fullUrl"] = Value::String(local.clone());
                        local.clone()
                    }
                    None => continue,
                },
            };
            by_reference.insert(full.clone(), full.clone());
            if let Some(local) = local {
                by_reference.entry(local).or_insert(full);
            }
        }
    }
    fn rewrite(value: &mut Value, by_reference: &HashMap<String, String>) {
        match value {
            Value::Object(object) => {
                rewrite_object(object, by_reference);
            }
            Value::Array(items) => {
                for item in items {
                    rewrite(item, by_reference);
                }
            }
            _ => {}
        }
    }
    fn rewrite_object(object: &mut Map<String, Value>, by_reference: &HashMap<String, String>) {
        for (key, child) in object.iter_mut() {
            match child {
                Value::String(reference) if key == "reference" => {
                    if let Some(full) = by_reference.get(reference.as_str()) {
                        *reference = full.clone();
                    }
                }
                _ => rewrite(child, by_reference),
            }
        }
    }
    if let Some(entries) = bundle["entry"].as_array_mut() {
        for entry in entries {
            rewrite(&mut entry["resource"], &by_reference);
        }
    }
}

/// Resource types that describe who or what, written once per mention by the maps: identical
/// ones are merged.
const SHARED_TYPES: &[&str] = &[
    "Practitioner",
    "PractitionerRole",
    "Organization",
    "Device",
    "Location",
    "Medication",
];

/// Merges identical Practitioners, Organizations and the like (equal apart from their id) into
/// one entry and points the references at it. Merging repeats until nothing changes: a merged
/// Organization can make two PractitionerRoles equal.
pub(crate) fn deduplicate(bundle: &mut Value) {
    loop {
        let Some(entries) = bundle["entry"].as_array() else {
            return;
        };
        let mut first_by_content: HashMap<Vec<u8>, &str> = HashMap::new();
        let mut replaced: HashMap<String, String> = HashMap::new();
        let mut fields = Vec::new();
        let mut key = Vec::new();
        for entry in entries {
            let Some(resource) = entry["resource"].as_object() else {
                continue;
            };
            let Some(kind) = resource.get("resourceType").and_then(Value::as_str) else {
                continue;
            };
            if !SHARED_TYPES.contains(&kind) {
                continue;
            }
            let Some(full) = entry["fullUrl"].as_str() else {
                continue;
            };
            // Borrow field pairs instead of cloning the resource tree. Match
            // Map::remove with preserve_order, which swaps in the last field.
            fields.clear();
            fields.extend(resource);
            if let Some(index) = fields.iter().position(|(name, _)| *name == "id") {
                fields.swap_remove(index);
            }
            // Retain the buffer after a hit. On a miss it becomes the stored key.
            key.clear();
            key.reserve(128);
            serde_json::to_writer(&mut key, &fields).expect("JSON fields serialize to bytes");
            if let Some(kept) = first_by_content.get(&key) {
                replaced.insert(full.to_owned(), (*kept).to_owned());
            } else {
                first_by_content.insert(std::mem::take(&mut key), full);
            }
        }
        if replaced.is_empty() {
            return;
        }
        if let Some(entries) = bundle["entry"].as_array_mut() {
            entries.retain(|e| {
                !e["fullUrl"]
                    .as_str()
                    .is_some_and(|f| replaced.contains_key(f))
            });
            for entry in entries.iter_mut() {
                repoint(&mut entry["resource"], &replaced);
            }
        }
    }
}

/// Resource types that are one thing whatever the place they are written in: the header's
/// encompassingEncounter and an Encounter Activity with the same id are one encounter; a
/// performer named only by its id is the practitioner described elsewhere with that id.
const ONE_PER_IDENTIFIER: &[&str] = &["Encounter", "Practitioner"];

/// Merges resources of the [`ONE_PER_IDENTIFIER`] types that share an identifier into the first
/// one: what the first lacks comes from the others, repeating elements are joined, and the
/// references point at the one kept.
pub(crate) fn merge_by_identifier(bundle: &mut Value) {
    let Some(entries) = bundle["entry"].as_array() else {
        return;
    };
    let mut kept_by_identifier: HashMap<String, usize> = HashMap::new();
    let mut merges: Vec<(usize, usize)> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let resource = &entry["resource"];
        if !resource["resourceType"]
            .as_str()
            .is_some_and(|kind| ONE_PER_IDENTIFIER.contains(&kind))
        {
            continue;
        }
        let keys: Vec<String> = resource["identifier"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| {
                let value = i["value"].as_str()?;
                // A bare OID (a root without an extension) names an assigning authority, which
                // examples share between people: not an identity.
                if i["system"] == "urn:ietf:rfc:3986" && value.starts_with("urn:oid:") {
                    return None;
                }
                Some(format!(
                    "{}|{}|{value}",
                    resource["resourceType"].as_str().unwrap_or_default(),
                    i["system"].as_str().unwrap_or_default()
                ))
            })
            .collect();
        match keys.iter().find_map(|k| kept_by_identifier.get(k)) {
            Some(&kept) => merges.push((kept, index)),
            None => {
                for key in keys {
                    kept_by_identifier.insert(key, index);
                }
            }
        }
    }
    if merges.is_empty() {
        return;
    }
    let mut replaced: HashMap<String, String> = HashMap::new();
    let mut removed = Vec::new();
    let Some(entries) = bundle["entry"].as_array_mut() else {
        return;
    };
    for (kept, other) in merges {
        let (Some(kept_url), Some(other_url)) = (
            entries[kept]["fullUrl"].as_str().map(str::to_owned),
            entries[other]["fullUrl"].as_str().map(str::to_owned),
        ) else {
            continue;
        };
        let other_resource = entries[other]["resource"].clone();
        merge_into(&mut entries[kept]["resource"], &other_resource);
        replaced.insert(other_url, kept_url);
        removed.push(other);
    }
    let mut index = 0;
    entries.retain(|_| {
        index += 1;
        !removed.contains(&(index - 1))
    });
    for entry in entries.iter_mut() {
        repoint(&mut entry["resource"], &replaced);
    }
}

/// A note's encounter is named by its id (`Reference.identifier`): when the Bundle has an
/// Encounter with that identifier, the reference points at its entry instead.
pub(crate) fn resolve_encounter_identifiers(bundle: &mut Value) {
    let Some(entries) = bundle["entry"].as_array() else {
        return;
    };
    let mut by_identifier: HashMap<(String, String), String> = HashMap::new();
    for entry in entries {
        let resource = &entry["resource"];
        if resource["resourceType"] != "Encounter" {
            continue;
        }
        let Some(full) = entry["fullUrl"].as_str() else {
            continue;
        };
        for identifier in resource["identifier"].as_array().into_iter().flatten() {
            if let Some(value) = identifier["value"].as_str() {
                let system = identifier["system"].as_str().unwrap_or_default();
                by_identifier
                    .entry((system.to_owned(), value.to_owned()))
                    .or_insert_with(|| full.to_owned());
            }
        }
    }
    let Some(entries) = bundle["entry"].as_array_mut() else {
        return;
    };
    for entry in entries {
        let Some(resource) = entry.get_mut("resource") else {
            continue;
        };
        if resource["resourceType"] != "DocumentReference" {
            continue;
        }
        let Some(references) = resource
            .get_mut("context")
            .and_then(|c| c.get_mut("encounter"))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for reference in references {
            let key = (
                reference["identifier"]["system"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                reference["identifier"]["value"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            );
            if let Some(full) = by_identifier.get(&key) {
                *reference = json!({ "reference": full });
            }
        }
    }
}

/// Adds to `kept` what it lacks of `other`: missing elements, items of repeating elements it
/// does not have yet; a value that is only data-absent gives way to a real one.
fn merge_into(kept: &mut Value, other: &Value) {
    let (Some(kept), Some(other)) = (kept.as_object_mut(), other.as_object()) else {
        return;
    };
    for (key, value) in other {
        if key == "id" {
            continue;
        }
        match (kept.get_mut(key), value) {
            (None, _) => {
                kept.insert(key.clone(), value.clone());
            }
            (Some(current), _) if is_absent(current) && !is_absent(value) => {
                *current = value.clone();
            }
            (Some(Value::Array(items)), Value::Array(more)) => {
                for item in more {
                    if !is_absent(item) && !items.contains(item) {
                        items.push(item.clone());
                    }
                }
            }
            _ => {}
        }
    }
}

/// A value that only says it is absent: a data-absent-reason extension and nothing else (or a
/// list of such).
fn is_absent(value: &Value) -> bool {
    const DATA_ABSENT: &str = "http://hl7.org/fhir/StructureDefinition/data-absent-reason";
    match value {
        Value::Array(items) => !items.is_empty() && items.iter().all(is_absent),
        Value::Object(object) => {
            object.len() == 1
                && object
                    .get("extension")
                    .and_then(Value::as_array)
                    .is_some_and(|e| !e.is_empty() && e.iter().all(|e| e["url"] == DATA_ABSENT))
        }
        _ => false,
    }
}

fn repoint(value: &mut Value, replaced: &HashMap<String, String>) {
    match value {
        Value::Object(object) => {
            for (key, child) in object.iter_mut() {
                match child {
                    Value::String(reference) if key == "reference" => {
                        if let Some(kept) = replaced.get(reference.as_str()) {
                            *reference = kept.clone();
                        }
                    }
                    _ => repoint(child, replaced),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                repoint(item, replaced);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod dedup_tests {
    use super::*;

    #[test]
    fn merges_only_matching_content_and_repoints_until_stable() {
        let mut bundle = json!({"entry": [
            {"fullUrl":"org1","resource":{"resourceType":"Organization","id":"1","name":"A","identifier":[{"id":"nested"}]}},
            {"fullUrl":"org2","resource":{"resourceType":"Organization","id":"2","name":"A","identifier":[{"id":"nested"}]}},
            {"fullUrl":"org3","resource":{"resourceType":"Organization","id":"3","name":"A","identifier":[{"id":"other"}]}},
            {"fullUrl":"role1","resource":{"resourceType":"PractitionerRole","organization":{"reference":"org1"}}},
            {"fullUrl":"role2","resource":{"resourceType":"PractitionerRole","organization":{"reference":"org2"}}},
            {"fullUrl":"obs","resource":{"resourceType":"Observation","performer":[{"reference":"role2"},{"reference":"org3"}]}},
        ]});
        let mut expected = bundle.clone();
        let entries = expected["entry"].as_array_mut().unwrap();
        entries.remove(4);
        entries.remove(1);
        entries[3]["resource"]["performer"][0]["reference"] = json!("role1");
        deduplicate(&mut bundle);
        assert_eq!(bundle.to_string(), expected.to_string());
        deduplicate(&mut bundle);
        assert_eq!(bundle, expected);
    }

    #[test]
    fn preserves_the_order_of_fields_after_removing_the_resource_id() {
        // Removing a middle id swaps the last field into its position.
        let mut bundle = json!({"entry":[
            {"fullUrl":"first","resource":{"resourceType":"Location","id":"1","name":"Office","status":"active"}},
            {"fullUrl":"second","resource":{"resourceType":"Location","status":"active","name":"Office"}},
            {"fullUrl":"third","resource":{"resourceType":"Location","name":"Office","status":"active"}}
        ]});
        let expected = json!({"entry":[bundle["entry"][0], bundle["entry"][2]]});
        deduplicate(&mut bundle);
        assert_eq!(bundle, expected);
    }
}
