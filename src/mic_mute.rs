// SPDX-License-Identifier: GPL-3.0-only

//! Tracks whether the default audio source (microphone) is muted, using `PipeWire`.
//!
//! The default source name comes from the `default` metadata object
//! (`default.audio.source`), and the mute state from each source node's `Props` param.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use pipewire::{
    metadata::{Metadata, MetadataListener},
    node::{Node, NodeListener},
    registry::{GlobalObject, Registry},
    spa::{
        self,
        param::ParamType,
        pod::{Pod, Value, deserialize::PodDeserializer},
        utils::dict::DictRef,
    },
    types::ObjectType,
};

struct Source {
    name: String,
    muted: bool,
    _node: Node,
    _listener: NodeListener,
}

pub struct MicMute {
    default_source: Option<String>,
    sources: HashMap<u32, Source>,
    metadata: Option<(u32, Metadata, MetadataListener)>,
    last: Option<bool>,
    notify: Box<dyn Fn(bool)>,
}

impl MicMute {
    pub fn new(notify: impl Fn(bool) + 'static) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            default_source: None,
            sources: HashMap::new(),
            metadata: None,
            last: None,
            notify: Box::new(notify),
        }))
    }

    pub fn global(this: &Rc<RefCell<Self>>, registry: &Registry, global: &GlobalObject<&DictRef>) {
        let Some(props) = global.props else { return };
        match global.type_ {
            ObjectType::Node => {
                let Some(media_class) = props.get("media.class") else {
                    return;
                };
                if !is_source_class(media_class) {
                    return;
                }
                let Some(name) = props.get("node.name") else {
                    return;
                };
                let Ok(node) = registry.bind::<Node, _>(global) else {
                    return;
                };
                let weak = Rc::downgrade(this);
                let id = global.id;
                let listener = node
                    .add_listener_local()
                    .param(move |_, _, _, _, pod| {
                        let Some(muted) = pod.and_then(mute_from_props) else {
                            return;
                        };
                        let Some(this) = weak.upgrade() else { return };
                        let mut this = this.borrow_mut();
                        if let Some(source) = this.sources.get_mut(&id) {
                            source.muted = muted;
                        }
                        this.update();
                    })
                    .register();
                node.subscribe_params(&[ParamType::Props]);
                this.borrow_mut().sources.insert(
                    id,
                    Source {
                        name: name.to_string(),
                        muted: false,
                        _node: node,
                        _listener: listener,
                    },
                );
            }
            ObjectType::Metadata if props.get("metadata.name") == Some("default") => {
                let Ok(metadata) = registry.bind::<Metadata, _>(global) else {
                    return;
                };
                let weak = Rc::downgrade(this);
                let listener = metadata
                    .add_listener_local()
                    .property(move |subject, key, _, value| {
                        // `key == None` means all properties were cleared.
                        if subject == 0
                            && matches!(key, None | Some("default.audio.source"))
                            && let Some(this) = weak.upgrade()
                        {
                            let mut this = this.borrow_mut();
                            this.default_source = value.and_then(parse_default_source);
                            this.update();
                        }
                        0
                    })
                    .register();
                this.borrow_mut().metadata = Some((global.id, metadata, listener));
            }
            _ => {}
        }
    }

    pub fn global_remove(&mut self, id: u32) {
        if self
            .metadata
            .as_ref()
            .is_some_and(|(md_id, ..)| *md_id == id)
        {
            self.metadata = None;
            self.default_source = None;
        } else if self.sources.remove(&id).is_none() {
            return;
        }
        self.update();
    }

    fn update(&mut self) {
        let muted = self.default_source.as_deref().is_some_and(|default| {
            self.sources
                .values()
                .any(|source| source.name == default && source.muted)
        });
        if self.last != Some(muted) {
            self.last = Some(muted);
            (self.notify)(muted);
        }
    }
}

fn is_source_class(media_class: &str) -> bool {
    media_class.starts_with("Audio/Source") || media_class == "Audio/Duplex"
}

/// Parses the `default.audio.source` metadata value, e.g. `{"name":"alsa_input.foo"}`.
fn parse_default_source(value: &str) -> Option<String> {
    let json: serde_json::Value = serde_json::from_str(value).ok()?;
    json.get("name")?.as_str().map(str::to_string)
}

/// Extracts the `mute` property from a node `Props` param.
fn mute_from_props(pod: &Pod) -> Option<bool> {
    let (_, Value::Object(object)) = PodDeserializer::deserialize_any_from(pod.as_bytes()).ok()?
    else {
        return None;
    };
    object.properties.iter().find_map(|prop| match prop.value {
        Value::Bool(muted) if prop.key == spa::sys::SPA_PROP_mute => Some(muted),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use spa::pod::{Object, Property, PropertyFlags, serialize::PodSerializer};
    use std::io::Cursor;

    fn props_pod(properties: Vec<Property>) -> Vec<u8> {
        let value = Value::Object(Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Props,
            id: spa::sys::SPA_PARAM_Props,
            properties,
        });
        PodSerializer::serialize(Cursor::new(Vec::new()), &value)
            .unwrap()
            .0
            .into_inner()
    }

    fn prop(key: u32, value: Value) -> Property {
        Property {
            key,
            flags: PropertyFlags::empty(),
            value,
        }
    }

    #[test]
    fn reads_mute_from_props() {
        for muted in [true, false] {
            let bytes = props_pod(vec![
                prop(spa::sys::SPA_PROP_volume, Value::Float(1.0)),
                prop(spa::sys::SPA_PROP_mute, Value::Bool(muted)),
            ]);
            let pod = Pod::from_bytes(&bytes).unwrap();
            assert_eq!(mute_from_props(pod), Some(muted));
        }
    }

    #[test]
    fn props_without_mute_are_ignored() {
        let bytes = props_pod(vec![prop(spa::sys::SPA_PROP_volume, Value::Float(1.0))]);
        let pod = Pod::from_bytes(&bytes).unwrap();
        assert_eq!(mute_from_props(pod), None);
    }

    #[test]
    fn parses_default_source_metadata() {
        assert_eq!(
            parse_default_source(r#"{"name":"alsa_input.usb-mic.analog-stereo"}"#).as_deref(),
            Some("alsa_input.usb-mic.analog-stereo")
        );
        assert_eq!(parse_default_source("not json"), None);
        assert_eq!(parse_default_source(r#"{"other":1}"#), None);
    }

    #[test]
    fn only_audio_sources_are_tracked() {
        assert!(is_source_class("Audio/Source"));
        assert!(is_source_class("Audio/Source/Virtual"));
        assert!(is_source_class("Audio/Duplex"));
        assert!(!is_source_class("Audio/Sink"));
        assert!(!is_source_class("Stream/Input/Audio"));
    }
}
