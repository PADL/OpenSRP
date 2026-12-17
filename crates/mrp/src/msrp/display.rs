// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

//! Compact log forms for MSRP state that has no `Display` of its own.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::model::{PortId, PortTable};

use super::bridge::SrClassPriorityMap;
use super::types::{MsrpTspec, SrClassId};

/// A port's name, or its number if it is not in the table.
pub(crate) struct PortName<'a>(pub &'a PortTable, pub PortId);

impl fmt::Display for PortName<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.get(&self.1) {
            Some(port) => f.write_str(&port.name),
            None => write!(f, "#{}", self.1),
        }
    }
}

/// Port names separated by commas.
pub(crate) struct PortNames<'a>(pub &'a PortTable, pub &'a BTreeSet<PortId>);

impl fmt::Display for PortNames<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, &id) in self.1.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            PortName(self.0, id).fmt(f)?;
        }
        Ok(())
    }
}

/// Each SR class's priority, e.g. `A:3 B:2`.
pub(crate) struct Priorities<'a>(pub &'a SrClassPriorityMap);

impl fmt::Display for Priorities<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        classes(
            f,
            self.0.iter().map(|(class, pcp)| (*class, u8::from(*pcp))),
        )
    }
}

/// Each SR class's queue, e.g. `A:4 B:3`.
pub(crate) struct Queues<'a>(pub &'a BTreeMap<SrClassId, u32>);

impl fmt::Display for Queues<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        classes(f, self.0.iter().map(|(class, queue)| (*class, *queue)))
    }
}

/// Each SR class's TSpecs, e.g. `A:224x1,224x1`.
pub(crate) struct Tspecs<'a>(pub &'a BTreeMap<SrClassId, Vec<MsrpTspec>>);

impl fmt::Display for Tspecs<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, (class, tspecs)) in self.0.iter().enumerate() {
            write!(f, "{}{class}:", if i > 0 { " " } else { "" })?;
            for (j, tspec) in tspecs.iter().enumerate() {
                write!(f, "{}{tspec}", if j > 0 { "," } else { "" })?;
            }
        }
        Ok(())
    }
}

fn classes<T: fmt::Display>(
    f: &mut fmt::Formatter<'_>,
    entries: impl Iterator<Item = (SrClassId, T)>,
) -> fmt::Result {
    for (i, (class, value)) in entries.enumerate() {
        write!(f, "{}{class}:{value}", if i > 0 { " " } else { "" })?;
    }
    Ok(())
}
