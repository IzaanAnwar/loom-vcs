//! What the last sweep judged in a copy's area, so the next one judges only entries that are new or replaced since.
//!
//! The record is the area's `settled` file: one line per judged entry, its identity and its path in the area. A path
//! whose entry now has another identity, or none, is listed again. A lost or torn record only lists entries again,
//! which costs a sweep that judges them once more and never a wrong judgement: the sweep still decides by identity.

use std::collections::BTreeMap;
use std::io::Read;

use super::area::{Area, SETTLED, SETTLED_NEXT, unhex};
use super::binding::Entry;
use super::identity::Identity;
use super::sys;
use crate::lanes::backend::AreaItem;
use crate::lanes::ids::hex;
use crate::{Error, Result};

/// The area's entries that are new or replaced since a sweep settled them.
pub fn unsettled(area: &Area) -> Result<Vec<AreaItem>> {
    let settled = read(area)?;
    let mut items = vec![];
    for item in area.items()? {
        let (at, identity) = located(area, &item)?;
        if settled.get(&at) != Some(&identity) {
            items.push(item);
        }
    }
    Ok(items)
}

/// Records `item` as judged, and drops the record of paths whose entry is gone or replaced.
pub fn settle(area: &Area, item: &AreaItem) -> Result<()> {
    let mut settled = read(area)?;
    let present: BTreeMap<String, Identity> =
        area.items()?.iter().map(|item| located(area, item)).collect::<Result<_>>()?;
    settled.retain(|at, identity| present.get(at) == Some(identity));
    let (at, identity) = located(area, item)?;
    if present.get(&at) == Some(&identity) {
        settled.insert(at, identity);
    }
    write(area, &settled)
}

/// An item's path in the area and its identity. A generation's binding names no path, so it is found by identity.
fn located(area: &Area, item: &AreaItem) -> Result<(String, Identity)> {
    match Entry::of(&item.binding)? {
        Entry::Foreign { identity, at } => Ok((at, identity)),
        Entry::Generation(identity) => {
            let slot = match item.entry {
                crate::lanes::decide::area::AreaEntry::Slot { generation, .. } => Some(generation),
                _ => None,
            };
            let at = area.path_of(&identity, slot)?.unwrap_or_default();
            Ok((at, identity))
        }
    }
}

fn read(area: &Area) -> Result<BTreeMap<String, Identity>> {
    let mut text = String::new();
    match area.dir.open_file_at(SETTLED) {
        Ok(mut file) => file.read_to_string(&mut text).map_err(Error::io("read the settled record"))?,
        Err(e) if sys::is_missing(&e) => 0,
        Err(e) => return Err(Error::io("open the settled record")(e)),
    };
    let mut settled = BTreeMap::new();
    for line in text.lines() {
        let Some((identity, at)) = line.split_once(' ') else { continue };
        if let Some(identity) = unhex(identity).and_then(|bytes| Identity::decode(&bytes).ok()) {
            settled.insert(at.to_string(), identity);
        }
    }
    Ok(settled)
}

/// Writes the record whole under another name and renames it over the old one, so a reader never sees half of it.
/// It is not flushed: a record lost to a power cut only makes the next sweep judge its entries again.
fn write(area: &Area, settled: &BTreeMap<String, Identity>) -> Result<()> {
    let mut text = String::new();
    for (at, identity) in settled {
        let mut bytes = vec![];
        identity.encode(&mut bytes);
        text.push_str(&format!("{} {at}\n", hex(&bytes)));
    }
    let io = |e| Error::io("write the settled record")(e);
    match area.dir.unlink_at(SETTLED_NEXT) {
        Err(e) if !sys::is_missing(&e) => return Err(io(e)),
        _ => {}
    }
    area.dir.create_file_at(SETTLED_NEXT, text.as_bytes(), 0o600).map_err(io)?;
    sys::rename_at(&area.dir, SETTLED_NEXT, SETTLED).map_err(io)
}
