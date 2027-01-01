//! The variant for any other name, such as `Other(String)`, of an enum that serializes as a name:
//! as its string, or as `{"other": string}` when the string alone would read back as another
//! variant.

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::de::DeserializeOwned;
use serde::de::IntoDeserializer;
use serde::de::value::Error;

/// An enum that serializes as a name, with a variant for the names it does not know.
pub(crate) trait OpenName: DeserializeOwned {
    /// Whether it is that variant.
    fn is_open(&self) -> bool;
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Wire<S> {
    Plain(S),
    Marked { other: S },
}

pub(crate) fn serialize<T: OpenName, S: Serializer>(name: &str, ser: S) -> Result<S::Ok, S::Error> {
    let plain: Result<T, Error> = T::deserialize(name.into_deserializer());
    match plain {
        Ok(read) if read.is_open() => Wire::Plain(name),
        _ => Wire::Marked { other: name },
    }
    .serialize(ser)
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    Wire::deserialize(de).map(|(Wire::Plain(name) | Wire::Marked { other: name })| name)
}
