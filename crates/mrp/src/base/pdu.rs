// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::collections::BTreeMap;

use super::cursor::Cursor;
use super::error::{CodecError, Result};
use super::event::AttributeEvent;
use super::types::{
    AttributeLength, AttributeListLength, AttributeSubtype, AttributeType, NumberOfValues,
    ProtocolVersion,
};
use super::value::{ApplicationCodec, AttributeValue};

pub const END_MARK: u16 = 0;

/// NumberOfValues is the low 13 bits of the VectorHeader (10.8.2.8 e).
pub const MAX_NUMBER_OF_VALUES: NumberOfValues = 0x1FFF;

const END_MARK_LENGTH: usize = 2;
const VECTOR_HEADER_LENGTH: usize = 2;
/// ProtocolVersion and the MRPDU EndMark.
const PDU_FRAMING_LENGTH: usize = 1 + END_MARK_LENGTH;

/// AttributeType, AttributeLength, any AttributeListLength and the Message EndMark.
fn message_framing_length(has_attribute_list_length: bool) -> usize {
    2 + if has_attribute_list_length { 2 } else { 0 } + END_MARK_LENGTH
}

/// ThreePackedEvents octets for `n` values, plus FourPackedEvents octets if subtyped.
fn packed_length(n: usize, has_subtype: bool) -> usize {
    n.div_ceil(3) + if has_subtype { n.div_ceil(4) } else { 0 }
}

/// The most values one vector may carry and still fit, alone, an MRPDU of `max_length` octets
/// (10.8.2.8 c, e); at least one, so a too-small budget still makes progress.
#[must_use]
pub fn max_vector_values(
    first_value_length: usize,
    has_subtype: bool,
    has_attribute_list_length: bool,
    max_length: usize,
) -> usize {
    let fixed = PDU_FRAMING_LENGTH
        + message_framing_length(has_attribute_list_length)
        + VECTOR_HEADER_LENGTH
        + first_value_length;
    // no more octets than 8191 subtyped values need
    let budget = max_length
        .saturating_sub(fixed)
        .min(2 * usize::from(MAX_NUMBER_OF_VALUES));
    // packed_length(n) >= 7n/12 with a subtype, so start there and step down (at most a few)
    let mut n = if has_subtype {
        budget * 12 / 7
    } else {
        budget * 3
    }
    .min(usize::from(MAX_NUMBER_OF_VALUES));
    while n > 1 && packed_length(n, has_subtype) > budget {
        n -= 1;
    }
    n.max(1)
}

/// Three AttributeEvents packed into one octet (10.8.2.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ThreePackedEvents(pub u8);

impl ThreePackedEvents {
    #[must_use]
    pub fn events(self) -> [u8; 3] {
        let v = self.0;
        [v / 36, (v % 36) / 6, v % 6]
    }

    /// Packs `values` three to an octet, padding the last octet with zeros.
    #[must_use]
    pub fn chunked(values: &[u8]) -> Vec<Self> {
        values
            .chunks(3)
            .map(|c| Self::from([at(c, 0), at(c, 1), at(c, 2)]))
            .collect()
    }
}

impl From<[u8; 3]> for ThreePackedEvents {
    fn from([a, b, c]: [u8; 3]) -> Self {
        Self(
            a.wrapping_mul(6)
                .wrapping_add(b)
                .wrapping_mul(6)
                .wrapping_add(c),
        )
    }
}

/// Four AttributeSubtypes packed into one octet (35.2.2.7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FourPackedEvents(pub u8);

impl FourPackedEvents {
    #[must_use]
    pub fn events(self) -> [u8; 4] {
        let v = self.0;
        [v >> 6, (v >> 4) & 3, (v >> 2) & 3, v & 3]
    }

    /// Packs `values` four to an octet, padding the last octet with zeros.
    #[must_use]
    pub fn chunked(values: &[u8]) -> Vec<Self> {
        values
            .chunks(4)
            .map(|c| Self::from([at(c, 0), at(c, 1), at(c, 2), at(c, 3)]))
            .collect()
    }
}

impl From<[u8; 4]> for FourPackedEvents {
    fn from([a, b, c, d]: [u8; 4]) -> Self {
        Self(
            a.wrapping_mul(64)
                .wrapping_add(b.wrapping_mul(16))
                .wrapping_add(c.wrapping_mul(4))
                .wrapping_add(d),
        )
    }
}

fn at(chunk: &[u8], i: usize) -> u8 {
    chunk.get(i).copied().unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum LeaveAllEvent {
    #[default]
    NullLeaveAllEvent = 0,
    LeaveAll = 1,
}

/// VectorHeader: 3-bit LeaveAllEvent and 13-bit NumberOfValues (10.8.2.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct VectorHeader {
    pub leave_all_event: LeaveAllEvent,
    pub number_of_values: NumberOfValues,
}

impl VectorHeader {
    /// # Errors
    /// `Truncated`, or `InvalidLeaveAllEvent` for a reserved LeaveAllEvent.
    pub fn parse(input: &mut Cursor<'_>) -> Result<Self> {
        let value = input.read_u16()?;
        let leave_all_event = match value >> 13 {
            0 => LeaveAllEvent::NullLeaveAllEvent,
            1 => LeaveAllEvent::LeaveAll,
            _ => return Err(CodecError::InvalidLeaveAllEvent),
        };
        Ok(Self {
            leave_all_event,
            number_of_values: value & MAX_NUMBER_OF_VALUES,
        })
    }

    pub fn serialize(&self, out: &mut Vec<u8>) {
        let value = (u16::from(self.leave_all_event as u8) << 13)
            | (self.number_of_values & MAX_NUMBER_OF_VALUES);
        out.extend_from_slice(&value.to_be_bytes());
    }
}

/// VectorAttribute (10.8.1.2): header, FirstValue and packed events.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VectorAttribute<V> {
    pub vector_header: VectorHeader,
    /// Present (and of AttributeLength octets) even when NumberOfValues is zero.
    pub first_value: V,
    pub three_packed_events: Vec<ThreePackedEvents>,
    pub four_packed_events: Option<Vec<FourPackedEvents>>,
}

impl<V: AttributeValue> VectorAttribute<V> {
    /// A vector without AttributeSubtypes; at most 8191 events (10.8.2.8 e).
    #[must_use]
    pub fn new(leave_all_event: LeaveAllEvent, first_value: V, events: &[AttributeEvent]) -> Self {
        debug_assert!(events.len() <= usize::from(MAX_NUMBER_OF_VALUES));
        let raw: Vec<u8> = events.iter().copied().map(u8::from).collect();
        Self {
            vector_header: VectorHeader {
                leave_all_event,
                number_of_values: number_of_values(events.len()),
            },
            first_value,
            three_packed_events: ThreePackedEvents::chunked(&raw),
            four_packed_events: None,
        }
    }

    /// A vector whose events each carry an AttributeSubtype; at most 8191 events.
    #[must_use]
    pub fn with_subtypes(
        leave_all_event: LeaveAllEvent,
        first_value: V,
        events: &[(AttributeEvent, AttributeSubtype)],
    ) -> Self {
        debug_assert!(events.len() <= usize::from(MAX_NUMBER_OF_VALUES));
        let (raw, subtypes): (Vec<u8>, Vec<u8>) =
            events.iter().map(|&(e, s)| (u8::from(e), s)).unzip();
        Self {
            vector_header: VectorHeader {
                leave_all_event,
                number_of_values: number_of_values(events.len()),
            },
            first_value,
            three_packed_events: ThreePackedEvents::chunked(&raw),
            four_packed_events: Some(FourPackedEvents::chunked(&subtypes)),
        }
    }

    #[must_use]
    pub fn leave_all_event(&self) -> LeaveAllEvent {
        self.vector_header.leave_all_event
    }

    #[must_use]
    pub fn number_of_values(&self) -> NumberOfValues {
        self.vector_header.number_of_values
    }

    /// Octets this vector serializes to.
    #[must_use]
    pub fn serialized_length(&self) -> usize {
        self.measure(&mut Vec::new())
    }

    /// As `serialized_length`, measuring the FirstValue in a reused buffer.
    fn measure(&self, scratch: &mut Vec<u8>) -> usize {
        scratch.clear();
        self.first_value.serialize(scratch);
        VECTOR_HEADER_LENGTH
            + scratch.len()
            + self.three_packed_events.len()
            + self.four_packed_events.as_ref().map_or(0, Vec::len)
    }

    /// The first NumberOfValues decoded events.
    /// # Errors
    /// `UnknownAttributeEvent` if any of them is a reserved value.
    pub fn attribute_events(&self) -> Result<Vec<AttributeEvent>> {
        self.three_packed_events
            .iter()
            .flat_map(|e| e.events())
            .take(usize::from(self.number_of_values()))
            .map(AttributeEvent::try_from)
            .collect()
    }

    /// All decoded subtypes, including padding, or None if the type has none.
    #[must_use]
    pub fn application_events(&self) -> Option<Vec<AttributeSubtype>> {
        self.four_packed_events
            .as_ref()
            .map(|events| events.iter().flat_map(|e| e.events()).collect())
    }

    /// # Errors
    /// `BadPduLength` when AttributeLength or NumberOfValues disagree with the input.
    pub fn parse<C: ApplicationCodec<Value = V>>(
        attribute_type: AttributeType,
        attribute_length: AttributeLength,
        input: &mut Cursor<'_>,
        codec: &C,
    ) -> Result<Self> {
        let vector_header = VectorHeader::parse(input)?;
        if input.remaining() < usize::from(attribute_length) {
            return Err(CodecError::BadPduLength);
        }
        let start = input.remaining();
        let first_value = codec.deserialize(attribute_type, input)?;
        // AttributeLength must equal the FirstValue octets actually consumed
        if start - input.remaining() != usize::from(attribute_length) {
            return Err(CodecError::BadPduLength);
        }
        let n = usize::from(vector_header.number_of_values);
        let three_packed_events = packed_events(input, n.div_ceil(3))?
            .iter()
            .copied()
            .map(ThreePackedEvents)
            .collect();
        let four_packed_events = if codec.has_attribute_subtype(attribute_type) {
            Some(
                packed_events(input, n.div_ceil(4))?
                    .iter()
                    .copied()
                    .map(FourPackedEvents)
                    .collect(),
            )
        } else {
            None
        };
        Ok(Self {
            vector_header,
            first_value,
            three_packed_events,
            four_packed_events,
        })
    }

    /// Appends the vector; returns the AttributeLength (FirstValue octets) written.
    pub fn serialize(&self, out: &mut Vec<u8>) -> AttributeLength {
        self.vector_header.serialize(out);
        let start = out.len();
        self.first_value.serialize(out);
        let attribute_length = AttributeLength::try_from(out.len() - start).unwrap_or(u8::MAX);
        out.extend(self.three_packed_events.iter().map(|e| e.0));
        out.extend(self.four_packed_events.iter().flatten().map(|e| e.0));
        attribute_length
    }
}

fn number_of_values(count: usize) -> NumberOfValues {
    NumberOfValues::try_from(count).unwrap_or(NumberOfValues::MAX)
}

/// A short packed-event array is `BadPduLength`, not `Truncated`.
fn packed_events<'a>(input: &mut Cursor<'a>, count: usize) -> Result<&'a [u8]> {
    input
        .read_bytes(count)
        .map_err(|_| CodecError::BadPduLength)
}

/// Message (10.8.1.2): one AttributeType and its list of VectorAttributes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Message<V> {
    pub attribute_type: AttributeType,
    pub attribute_list: Vec<VectorAttribute<V>>,
}

impl<V: AttributeValue> Message<V> {
    #[must_use]
    pub fn new(attribute_type: AttributeType, attribute_list: Vec<VectorAttribute<V>>) -> Self {
        Self {
            attribute_type,
            attribute_list,
        }
    }

    /// # Errors
    /// After `UnknownAttributeType` the cursor is past the Message; otherwise unspecified.
    pub fn parse<C: ApplicationCodec<Value = V>>(
        input: &mut Cursor<'_>,
        codec: &C,
    ) -> Result<Self> {
        let attribute_type = input.read_u8()?;
        let attribute_length = input.read_u8()?;
        let list_length = if codec.has_attribute_list_length() {
            let len = input.read_u16()?;
            if usize::from(len) > input.remaining() {
                return Err(CodecError::BadPduLength);
            }
            Some(len)
        } else {
            None
        };

        // 10.8.3.5(c)1): skip an unrecognized AttributeType to its EndMark
        if !codec.valid_attribute_types().contains(&attribute_type) {
            skip_attribute_list(input, attribute_length, list_length)?;
            return Err(CodecError::UnknownAttributeType);
        }

        let mut attribute_list = Vec::new();
        let start = input.remaining();
        // 10.8.3.1: fewer than two octets left is an implicit EndMark
        while input.remaining() >= 2 {
            let at_end = match list_length {
                Some(len) => is_list_end(start - input.remaining(), len),
                None => input.peek_u16()? == END_MARK,
            };
            if at_end {
                break;
            }
            attribute_list.push(VectorAttribute::parse(
                attribute_type,
                attribute_length,
                input,
                codec,
            )?);
        }

        // the end of the PDU is itself an EndMark; a lone octet is a truncated tail
        match input.remaining() {
            0 => {}
            1 => return Err(CodecError::BadPduLength),
            _ => {
                if input.read_u16()? != END_MARK {
                    return Err(CodecError::BadPduEndMark);
                }
            }
        }
        Ok(Self::new(attribute_type, attribute_list))
    }

    pub fn serialize<C: ApplicationCodec<Value = V>>(&self, out: &mut Vec<u8>, codec: &C) {
        out.push(self.attribute_type);
        let attribute_length_pos = out.len();
        out.push(0);
        let list_length_pos = codec.has_attribute_list_length().then(|| {
            out.extend_from_slice(&[0, 0]);
            out.len() - 2
        });
        let attribute_length = self
            .attribute_list
            .iter()
            .fold(0, |_, attribute| attribute.serialize(out));
        out.extend_from_slice(&END_MARK.to_be_bytes());
        out[attribute_length_pos] = attribute_length;
        if let Some(pos) = list_length_pos {
            let len = AttributeListLength::try_from(out.len() - pos - 2).unwrap_or(u16::MAX);
            out[pos..pos + 2].copy_from_slice(&len.to_be_bytes());
        }
    }
}

/// 10.8.3.5: advance past an unrecognized type's VectorAttributes and EndMark. Each is
/// VectorHeader + FirstValue + ThreePackedEvents; an unknown type has no subtypes.
fn skip_attribute_list(
    input: &mut Cursor<'_>,
    attribute_length: AttributeLength,
    list_length: Option<AttributeListLength>,
) -> Result<()> {
    let start = input.remaining();
    loop {
        let at_end = match list_length {
            Some(len) => is_list_end(start - input.remaining(), len),
            None => input.peek_u16()? == END_MARK,
        };
        if at_end {
            break;
        }
        let header = VectorHeader::parse(input)?;
        let skip = usize::from(attribute_length) + usize::from(header.number_of_values).div_ceil(3);
        input.skip(skip).map_err(|_| CodecError::BadPduLength)?;
        if input.is_empty() {
            break;
        }
    }
    if input.read_u16()? != END_MARK {
        return Err(CodecError::BadPduEndMark);
    }
    Ok(())
}

/// True once `processed` octets reach the AttributeListLength less its EndMark.
fn is_list_end(processed: usize, list_length: AttributeListLength) -> bool {
    usize::from(list_length).checked_sub(2) == Some(processed)
}

/// MRPDU (10.8.1.2): ProtocolVersion and Messages.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Mrpdu<V> {
    pub protocol_version: ProtocolVersion,
    pub messages: Vec<Message<V>>,
}

impl<V: AttributeValue> Mrpdu<V> {
    #[must_use]
    pub fn new(protocol_version: ProtocolVersion, messages: Vec<Message<V>>) -> Self {
        Self {
            protocol_version,
            messages,
        }
    }

    /// Keeps the Messages preceding a malformed field and discards the rest.
    /// # Errors
    /// Only `Truncated`, for an empty input.
    pub fn parse<C: ApplicationCodec<Value = V>>(
        input: &mut Cursor<'_>,
        codec: &C,
    ) -> Result<Self> {
        let protocol_version = input.read_u8()?;
        let mut messages = Vec::new();
        while input.peek_u16().is_ok_and(|mark| mark != END_MARK) {
            match Message::parse(input, codec) {
                Ok(message) => messages.push(message),
                // 10.8.3.5: a higher-version PDU's unknown attributes are skipped
                Err(CodecError::UnknownAttributeType | CodecError::UnknownAttributeEvent)
                    if protocol_version > codec.protocol_version() => {}
                Err(_) => break,
            }
        }
        Ok(Self::new(protocol_version, messages))
    }

    /// # Errors
    /// Only `Truncated`, for an empty input.
    pub fn from_bytes<C: ApplicationCodec<Value = V>>(bytes: &[u8], codec: &C) -> Result<Self> {
        Self::parse(&mut Cursor::new(bytes), codec)
    }

    pub fn serialize<C: ApplicationCodec<Value = V>>(&self, out: &mut Vec<u8>, codec: &C) {
        out.push(self.protocol_version);
        for message in &self.messages {
            message.serialize(out, codec);
        }
        out.extend_from_slice(&END_MARK.to_be_bytes());
    }

    /// Packs whole vectors greedily into MRPDUs of at most `max_length` octets (10.8.2.8 c);
    /// a vector too large for any MRPDU is sent alone, oversized.
    #[must_use]
    pub fn fragment<C: ApplicationCodec<Value = V>>(
        codec: &C,
        messages: Vec<Message<V>>,
        max_length: usize,
    ) -> Vec<Self> {
        let message_framing = message_framing_length(codec.has_attribute_list_length());
        let mut pdus = Vec::new();
        let mut current: Vec<Message<V>> = Vec::new();
        let mut length = PDU_FRAMING_LENGTH;
        let mut leave_all_pdu: BTreeMap<AttributeType, usize> = BTreeMap::new();
        let mut scratch = Vec::new();
        for message in messages {
            let attribute_type = message.attribute_type;
            let mut vectors = Vec::new();
            for mut vector in message.attribute_list {
                let vector_length = vector.measure(&mut scratch);
                let framing = if vectors.is_empty() {
                    message_framing
                } else {
                    0
                };
                if length + framing + vector_length > max_length
                    && !(current.is_empty() && vectors.is_empty())
                {
                    if !vectors.is_empty() {
                        current.push(Message::new(attribute_type, std::mem::take(&mut vectors)));
                    }
                    pdus.push(Self::new(
                        codec.protocol_version(),
                        std::mem::take(&mut current),
                    ));
                    length = PDU_FRAMING_LENGTH;
                }
                // only the first MRPDU of a type keeps its LeaveAll: one repeated later is a new
                // rLA! returning the earlier fragments' registrations to LV
                if vector.leave_all_event() == LeaveAllEvent::LeaveAll
                    && *leave_all_pdu.entry(attribute_type).or_insert(pdus.len()) != pdus.len()
                {
                    vector.vector_header.leave_all_event = LeaveAllEvent::NullLeaveAllEvent;
                    // a bare LeaveAll vector then has nothing left to say (10.8.2.8 g)
                    if vector.number_of_values() == 0 {
                        continue;
                    }
                }
                if vectors.is_empty() {
                    length += message_framing;
                }
                length += vector_length;
                vectors.push(vector);
            }
            if !vectors.is_empty() {
                current.push(Message::new(attribute_type, vectors));
            }
        }
        if !current.is_empty() {
            pdus.push(Self::new(codec.protocol_version(), current));
        }
        pdus
    }

    #[must_use]
    pub fn to_bytes<C: ApplicationCodec<Value = V>>(&self, codec: &C) -> Vec<u8> {
        let mut out = Vec::new();
        self.serialize(&mut out, codec);
        out
    }
}
