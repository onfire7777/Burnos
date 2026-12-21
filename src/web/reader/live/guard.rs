//! Keep the server's original node handle throughout review. A fresh
//! accessibility listing would silently replace it with a new handle.
//! Every selector in this file is a constant, including those for boolean
//! attributes (getAttribute returns "" for both missing and bare flags).
use super::{Binding, Browser, Kind, STALE, snapshot};
use crate::{Result, hash_bytes};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

type Guards = HashMap<String, Marker>;

#[derive(Clone)]
pub(super) struct Marker {
    pub(super) digest: String,
    blocked: bool,
    public: bool,
}

impl Browser {
    fn guards(&mut self) -> Result<Guards> {
        let mut schema = json!({
            "ref[]":"[data-obscura-ref]@data-obscura-ref",
            "blocked[]": "[disabled], [readonly], [hidden], [inert], [hidden] [data-obscura-ref], [inert] [data-obscura-ref], fieldset[disabled] [data-obscura-ref], [aria-disabled=true], [aria-readonly=true], [aria-hidden=true], [aria-hidden=true] [data-obscura-ref], [aria-disabled=true] [data-obscura-ref]",
            "labels[]": "label",
            "label_for[]": "label@for",
            "caption[]": "button, [role=tab], div[role=button], span[role=button]",
            "caption_id[]": "button, [role=tab], div[role=button], span[role=button]"
        });
        // The last @ in a schema entry requests a single attribute for
        // *all* matching elements. Never request field values or HTML.
        for item in ["blocked[]", "caption_id[]"] {
            schema[item] = Value::String(format!(
                "{}@data-obscura-ref",
                schema[item].as_str().ok_or(STALE)?
            ));
        }
        const ATTRS: &[&str] = &[
            "id",
            "type",
            "name",
            "role",
            "autocomplete",
            "aria-label",
            "aria-labelledby",
            "placeholder",
            "title",
            "form",
            "formaction",
            "aria-disabled",
            "aria-readonly",
            "aria-checked",
            "aria-pressed",
            "aria-expanded",
            "aria-selected",
            "aria-hidden",
        ];
        for name in ATTRS {
            schema[format!("{name}[]")] = json!(format!("[data-obscura-ref]@{name}"));
        }
        let response = self.call("browser_extract", json!({"schema":schema}))?;
        let data: Value = serde_json::from_str(&response).map_err(|_| STALE)?;
        let items = |key: &str| data[key].as_array().ok_or(STALE);
        let refs = items("ref")?;
        if refs.len() > 4096
            || ATTRS
                .iter()
                .any(|key| !items(key).is_ok_and(|a| a.len() == refs.len()))
        {
            return Err(STALE.into());
        }
        let blocked = items("blocked")?
            .iter()
            .filter_map(Value::as_str)
            .collect::<HashSet<_>>();
        let captions = items("caption_id")?
            .iter()
            .zip(items("caption")?)
            .filter_map(|(id, v)| Some((id.as_str()?, v.as_str()?)))
            .collect::<HashMap<_, _>>();
        let labels = hash_bytes(&serde_json::to_vec(&(
            items("labels")?,
            items("label_for")?,
        ))?);
        let mut by_key = HashMap::new();
        for (index, item) in refs.iter().enumerate() {
            let key = item.as_str().ok_or(STALE)?;
            let get = |attribute: &str| data[attribute][index].as_str().unwrap_or("");
            let disabled = blocked.contains(key)
                || ["aria-disabled", "aria-readonly", "aria-hidden"]
                    .iter()
                    .any(|name| get(name).eq_ignore_ascii_case("true"));
            let public = matches!(
                get("type").to_ascii_lowercase().as_str(),
                "" | "text" | "search"
            ) && matches!(
                get("autocomplete").to_ascii_lowercase().as_str(),
                "" | "on" | "off"
            ) && ["name", "id", "aria-label", "placeholder", "title"]
                .iter()
                .all(|attr| snapshot::public_field(get(attr)));
            let values = ATTRS.iter().map(|name| get(name)).collect::<Vec<_>>();
            let digest = hash_bytes(&serde_json::to_vec(&(values, captions.get(key), &labels))?);
            if by_key
                .insert(
                    key.to_owned(),
                    Marker {
                        digest,
                        blocked: disabled,
                        public,
                    },
                )
                .is_some()
            {
                return Err(STALE.into());
            }
        }
        Ok(by_key)
    }
    pub(super) fn remember(&mut self, page: &mut super::Page) -> Result<()> {
        self.bindings.clear();
        if page.flagged || !page.controls.iter().any(|c| c.live.is_some()) {
            return Ok(());
        }
        let guards = self.guards()?;
        for control in &mut page.controls {
            let Some(binding) = &control.live else {
                continue;
            };
            let marker = guards.get(&binding.key).ok_or(STALE)?;
            if marker.blocked || (binding.kind == Kind::Fill && !marker.public) {
                control.live = None;
                control.state = if marker.blocked {
                    "Unavailable"
                } else {
                    "Private"
                };
            } else {
                self.bindings.push((
                    binding.clone(),
                    marker.clone(),
                    control.label.clone(),
                    control.state,
                ));
            }
        }
        Ok(())
    }
    pub(super) fn validate(&mut self, binding: &Binding) -> Result<(String, &'static str)> {
        let entries = std::mem::take(&mut self.bindings);
        let (_, expected, label, state) = entries
            .into_iter()
            .find(|(b, ..)| b == binding)
            .ok_or(STALE)?;
        let markers = self.guards()?;
        let fresh = markers.get(&binding.key).ok_or(STALE)?;
        if fresh.blocked
            || (binding.kind == Kind::Fill && !fresh.public)
            || fresh.digest != expected.digest
            || self.location()? != self.address
            || self.attribute(binding, "data-obscura-ref")? != binding.key
        {
            return Err(STALE.into());
        }
        Ok((label, state))
    }
}
