//
// Copyright (c) 2024-2026 PADL Software Pty Ltd
//
// Licensed under the Apache License, Version 2.0 (the License);
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an 'AS IS' BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//

import BinaryParsing
import IEEE802
import Logging

// 10.7.8 Registrar Administrative Control: how the Registrar records declarations, independent of
// what the Applicant declares.
public enum RegistrarAdministrativeControl: Sendable {
  case normalRegistration // register/deregister normally from received messages
  case registrationFixed // Registrar held IN regardless of received messages (New still propagated)
  case registrationForbidden // Registrar held MT: no registration
}

// 10.7.7 Applicant Administrative Control (plus the New-Only mode, Table 10-3 fn 12): how the
// Applicant declares, independent of what the Registrar records.
public enum ApplicantAdministrativeControl: Sendable {
  case normalParticipant // declares normally in MRP exchanges
  case newOnlyParticipant // a received LeaveAll returns it to VO, not LO (fn 1 behaviour)
}

// The Registrar and Applicant controls are orthogonal (10.7.7 vs 10.7.8): keep them as separate
// fields rather than one conflated value. Both default to normal; no application overrides them
// today, so this is a latent capability wired for correctness.
public struct AdministrativeControl: Sendable {
  public var registrar: RegistrarAdministrativeControl
  public var applicant: ApplicantAdministrativeControl

  public init(
    registrar: RegistrarAdministrativeControl = .normalRegistration,
    applicant: ApplicantAdministrativeControl = .normalParticipant
  ) {
    self.registrar = registrar
    self.applicant = applicant
  }
}

public typealias AttributeSubtype = UInt8

public protocol Application<P>: Actor, Equatable, Hashable, Sendable {
  associatedtype P: Port

  typealias ApplyFunction<T> = (Participant<Self>) throws -> T
  typealias AsyncApplyFunction<T> = (Participant<Self>) async throws -> T

  nonisolated var validAttributeTypes: ClosedRange<AttributeType> { get }
  nonisolated var groupAddress: EUI48 { get }
  nonisolated var etherType: UInt16 { get }
  nonisolated var protocolVersion: ProtocolVersion { get }
  nonisolated var hasAttributeListLength: Bool { get }
  nonisolated var name: String { get }

  nonisolated var controller: MRPController<P>? { get }

  // notifications from controller when a port is added, didUpdated or removed
  // if contextIdentifier is MAPBaseSpanningTreeContext, the ports are physical
  // ports on the bridge; otherwise, they are virtual ports managed by MVRP.
  func didAdd(contextIdentifier: MAPContextIdentifier, with context: MAPContext<P>) async throws
  func didUpdate(contextIdentifier: MAPContextIdentifier, with context: MAPContext<P>) async throws
  func didRemove(contextIdentifier: MAPContextIdentifier, with context: MAPContext<P>) async throws

  // A Port's Forwarding-set membership changed; stpPortState is the new state (nil = AF_UNSPEC,
  // i.e.
  // treated as Forwarding). Forwarding is derived (.isForwarding, nil-lenient), not passed. Generic
  // MRP apps re-propagate per 10.3 c/d/e/f; MSRP re-derives its own declarations via its recompute.
  func didChangeForwardingState(
    port: P,
    stpPortState: STPPortState?,
    for contextIdentifier: MAPContextIdentifier
  ) async throws

  // withdraw programmed hardware state on graceful shutdown, while the bridge is still usable
  func shutdown() async

  // apply for all participants. if contextIdentifier is nil, then all participants are called
  // regardless of contextIdentifier.
  @discardableResult
  func apply<T>(
    for contextIdentifier: MAPContextIdentifier?,
    _ block: ApplyFunction<T>
  ) rethrows -> [T]

  @discardableResult
  func apply<T>(
    for contextIdentifier: MAPContextIdentifier?,
    _ block: AsyncApplyFunction<T>
  ) async rethrows -> [T]

  nonisolated func hasAttributeSubtype(for: AttributeType) -> Bool
  nonisolated func administrativeControl(for: AttributeType) throws -> AdministrativeControl
  nonisolated var nonBaseContextsSupported: Bool { get }

  // When true, the Registrar leaves immediately on a received Leave (IN / rLv! -> (Lv) -> MT),
  // skipping the leavetimer. Avnu ProAV Bridge §9.2 mandates this for MSRP only; default false.
  nonisolated var registrarLeaveImmediate: Bool { get }

  // Return false to hold the Registrar in MT (no New/Join indication).
  // Re-evaluated on every event, so registration proceeds on a later
  // declaration once it returns true (no replay needed). See 35.1.3.1.
  nonisolated func isRegistrationAllowed(
    for attributeType: AttributeType,
    attributeSubtype: AttributeSubtype?,
    attributeValue: some Value,
    on port: P
  ) -> Bool

  nonisolated func makeNullValue(for attributeType: AttributeType) throws -> any Value
  nonisolated func deserialize(
    attributeOfType attributeType: AttributeType,
    from input: inout ParserSpan
  ) throws -> any Value

  func joinIndicated(
    contextIdentifier: MAPContextIdentifier,
    port: P,
    attributeType: AttributeType,
    attributeSubtype: AttributeSubtype?,
    attributeValue: some Value,
    isNew: Bool,
    eventSource: EventSource
  ) async throws

  func leaveIndicated(
    contextIdentifier: MAPContextIdentifier,
    port: P,
    attributeType: AttributeType,
    attributeSubtype: AttributeSubtype?,
    attributeValue: some Value,
    eventSource: EventSource
  ) async throws

  func periodic(for contextIdentifier: MAPContextIdentifier?) async throws
}

public extension Application {
  nonisolated func hash(into hasher: inout Hasher) {
    etherType.hash(into: &hasher)
  }

  nonisolated static func == (lhs: Self, rhs: Self) -> Bool {
    lhs.etherType == rhs.etherType
  }
}

extension Application {
  typealias ParticipantSpecificApplyFunction<T> = (Participant<Self>) -> (T) throws -> ()
  typealias AsyncParticipantSpecificApplyFunction<T> = (Participant<Self>) -> (T) async throws -> ()

  private func apply<T>(
    for contextIdentifier: MAPContextIdentifier,
    with arg: T,
    _ block: ParticipantSpecificApplyFunction<T>
  ) throws {
    try apply(for: contextIdentifier) { participant in
      try block(participant)(arg)
    }
  }

  func findParticipants(for contextIdentifier: MAPContextIdentifier? = nil)
    -> [Participant<Self>]
  {
    apply(for: contextIdentifier) { $0 }
  }

  func findParticipant(
    for contextIdentifier: MAPContextIdentifier? = nil,
    port: P
  ) throws -> Participant<Self> {
    guard let participant = findParticipants(for: contextIdentifier)
      .first(where: { $0.port == port })
    else {
      throw MRPError.participantNotFound
    }
    return participant
  }

  func join(
    attributeType: AttributeType,
    attributeSubtype: AttributeSubtype? = nil,
    attributeValue: some Value,
    isNew: Bool,
    for contextIdentifier: MAPContextIdentifier
  ) throws {
    try apply(for: contextIdentifier) { participant in
      try participant.join(
        attributeType: attributeType,
        attributeSubtype: attributeSubtype,
        attributeValue: attributeValue,
        isNew: isNew,
        eventSource: .application
      )
    }
  }

  func leave(
    attributeType: AttributeType,
    attributeSubtype: AttributeSubtype? = nil,
    attributeValue: some Value,
    for contextIdentifier: MAPContextIdentifier
  ) throws {
    // skip a participant holding no such attribute so it cannot abort the Leave on
    // the others; throw only if there were participants and none of them held it
    let held = try apply(for: contextIdentifier) { participant in
      guard !participant.findAllAttributesUnchecked(
        attributeType: attributeType,
        matching: .matchIdentity(attributeValue),
        isolation: self
      ).isEmpty else { return false }
      try participant.leave(
        attributeType: attributeType,
        attributeSubtype: attributeSubtype,
        attributeValue: attributeValue,
        eventSource: .application
      )
      return true
    }
    if !held.isEmpty, !held.contains(true) {
      throw MRPError.invalidAttributeValue
    }
  }

  func rx(packet: IEEE802Packet, from port: P) throws {
    // An MRPDU is by definition addressed to the application group address
    // (802.1Q §10.5 a, §11.2.3.1.3); our EtherType-only BPF snoop over-captures
    // frames a real bridge's MRP entity would never see, so drop the rest.
    guard _isEqualMacAddress(packet.destMacAddress, groupAddress) else { return }
    let pdu = try packet.payload.withParserSpan { input in
      try MRPDU(parsing: &input, application: self)
    }
    try rx(
      pdu: pdu,
      for: MAPContextIdentifier(packet: packet),
      from: port,
      sourceMacAddress: packet.sourceMacAddress
    )
  }

  func rx(
    pdu: MRPDU,
    for contextIdentifier: MAPContextIdentifier,
    from port: P,
    sourceMacAddress: EUI48
  ) throws {
    let participant = try findParticipant(for: contextIdentifier, port: port)
    try participant.rx(pdu: pdu, sourceMacAddress: sourceMacAddress)
  }

  func flush(for contextIdentifier: MAPContextIdentifier) throws {
    try apply(for: contextIdentifier) { try $0.flush() }
  }

  func flush(for contextIdentifier: MAPContextIdentifier, port: P) throws {
    try findParticipant(for: contextIdentifier, port: port).flush()
  }

  func redeclare(for contextIdentifier: MAPContextIdentifier) throws {
    try apply(for: contextIdentifier) { try $0.redeclare() }
  }

  func redeclare(for contextIdentifier: MAPContextIdentifier, port: P) throws {
    try findParticipant(for: contextIdentifier, port: port).redeclare()
  }

  // 10.3 NOTE: a Port leaving the active topology transmits a Leave for every attribute it had
  // declared, so downstream FDBs are updated (11.2.1.2). Registrations on the Port are unaffected.
  func leave(for contextIdentifier: MAPContextIdentifier, port: P) throws {
    try findParticipant(for: contextIdentifier, port: port).leave()
  }
}
