use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub(super) fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    to_wide(path).serialize(serializer)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
    Vec::<u16>::deserialize(deserializer).map(from_wide)
}

fn to_wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().collect()
}

fn from_wide(units: Vec<u16>) -> PathBuf {
    OsString::from_wide(&units).into()
}

pub(super) mod optional {
    use super::*;

    pub(in crate::protocol) fn serialize<S: Serializer>(
        path: &Option<PathBuf>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        path.as_deref().map(to_wide).serialize(serializer)
    }

    pub(in crate::protocol) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<PathBuf>, D::Error> {
        Option::<Vec<u16>>::deserialize(deserializer).map(|path| path.map(from_wide))
    }
}

#[cfg(test)]
#[test]
fn spawn_wire_round_trips_windows_paths_with_unpaired_utf16() {
    use crate::TermSpawnSpec;

    let mut units: Vec<_> = r"C:\example".encode_utf16().collect();
    units.push(0xd800);
    let mut spec = TermSpawnSpec::new(from_wide(units.clone()));
    spec.cwd = Some(from_wide(units));
    let frame = postcard::to_stdvec(&spec).unwrap();
    assert_eq!(postcard::from_bytes::<TermSpawnSpec>(&frame).unwrap(), spec);
}
