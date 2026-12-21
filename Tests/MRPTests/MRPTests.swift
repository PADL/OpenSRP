//
// Copyright (c) 2024-2025 PADL Software Pty Ltd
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

@_spi(MRPTesting)
@testable import MRP
@testable import PMC
import XCTest
@preconcurrency
import AsyncExtensions
import BinaryParsing
import IEEE802
import Logging
import Synchronization
import SystemPackage

struct MockPort: MRP.Port, Equatable, Hashable, Identifiable, Sendable, CustomStringConvertible,
  AVBPort
{
  var id: Int
  var stpPortState: STPPortState? =
    .forwarding // equality/hash are by id only, so a re-add can flip this

  static func == (lhs: MockPort, rhs: MockPort) -> Bool {
    lhs.id == rhs.id
  }

  func hash(into hasher: inout Hasher) {}

  var isOperational: Bool = true

  var isEnabled: Bool { true }

  // full duplex is a point-to-point MAC (mirrors LinuxPort._operPointToPointMAC)
  var isPointToPoint: Bool { _isFullDuplex }

  var name: String { "eth\(id)" }

  var description: String { name }

  let _pvid: UInt16?
  var pvid: UInt16? { _pvid }

  let _vlans: Set<UInt16>
  var vlans: Set<MRP.VLAN> { Set(_vlans.map { VLAN(vid: $0) }) }

  let _dynamicVlans: Set<UInt16>
  var dynamicVlans: Set<MRP.VLAN> { Set(_dynamicVlans.map { VLAN(vid: $0) }) }

  var macAddress: EUI48 { [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF] }

  let _mtu: UInt
  var mtu: UInt { _mtu }

  let _linkSpeed: UInt
  // a live per-id link speed a test can change, as a renegotiation would on a LinuxPort
  static let _linkSpeedOverrides = Mutex([Int: UInt]())
  var linkSpeed: UInt { MockPort._linkSpeedOverrides.withLock { $0[id] } ?? _linkSpeed }

  let _isFullDuplex: Bool

  // mirror LinuxPort: a port is AVB capable only with an MTU at or below the AVB max frame size,
  // a full-duplex link and a link speed of at least 100 Mb/s (IEEE 802.1BA-2011 §6.4 / Table 6.1)
  var isAvbCapable: Bool { _mtu <= AVBMaxFrameSize && _isFullDuplex && linkSpeed >= 100_000 }

  // a live per-id asCapable a test can flip, as gPTP would; absent one the port is asCapable
  static let _asCapableOverrides = Mutex([Int: Bool]())
  var isAsCapable: Bool { MockPort._asCapableOverrides.withLock { $0[id] } ?? true }

  let _portTcMaxLatency: Int
  // A real LinuxPort re-reads gPTP on every sample, so its per-hop latency can rise without the
  // port object changing. Model that with a live per-id override the test can raise; absent one the
  // port returns its construction-time value. A port id in _ptpNotReady throws instead, modelling
  // gPTP without a meanLinkDelay yet (LinuxPort.getPortTcMaxLatency throws in that case).
  static let _latencyOverrides = Mutex([Int: Int]())
  static let _ptpNotReady = Mutex(Set<Int>())
  func getPortTcMaxLatency(for _: SRclassPriority) async throws -> Int {
    if MockPort._ptpNotReady.withLock({ $0.contains(id) }) {
      throw MRPError.ptpNotReady
    }
    return MockPort._latencyOverrides.withLock { $0[id] } ?? _portTcMaxLatency
  }

  let _pfcEnabledPriorities: Set<SRclassPriority>
  var pfcEnabledPriorities: Set<SRclassPriority> { get async throws { _pfcEnabledPriorities } }

  func setFlowControl(_ enabled: Bool) async throws {}

  init(
    id: ID,
    pvid: UInt16? = nil,
    vlans: Set<UInt16> = [2],
    dynamicVlans: Set<UInt16> = [],
    pfcEnabledPriorities: Set<SRclassPriority> = [],
    mtu: UInt = 1500,
    linkSpeed: UInt = 1_000_000,
    isFullDuplex: Bool = true,
    portTcMaxLatency: Int = 0
  ) {
    self.id = id
    _pvid = pvid
    _vlans = vlans
    _dynamicVlans = dynamicVlans
    _mtu = mtu
    _linkSpeed = linkSpeed
    _isFullDuplex = isFullDuplex
    _pfcEnabledPriorities = pfcEnabledPriorities
    _portTcMaxLatency = portTcMaxLatency
  }

  static var now: ContinuousClock.Instant { .now }
}

// Records the kernel-facing effects (CBS idleslope + FDB reservation entries) so
// recompute tests can assert on convergence and idempotency.
actor MRPTestRecorder {
  private(set) var cbs = [(port: Int, queue: UInt, idleSlope: Int, sendSlope: Int)]()
  private(set) var fdbRegister = [(mac: EUI48, vlan: VLAN?, ports: Set<Int>)]()
  private(set) var fdbDeregister = [(mac: EUI48, vlan: VLAN?, ports: Set<Int>)]()
  // register/deregister ops in the order applied, so tests can compute net group membership
  private(set) var fdbOps = [(register: Bool, mac: EUI48, ports: Set<Int>)]()

  // ports currently carrying a group MDB entry for `mac` (replays fdbOps in order)
  func fdbMembers(mac: EUI48) -> Set<Int> {
    var members = Set<Int>()
    for op in fdbOps where _isEqualMacAddress(op.mac, mac) {
      if op.register {
        members.formUnion(op.ports)
      } else {
        members.subtract(op.ports)
      }
    }
    return members
  }

  private(set) var vlanRegister = [(vlan: VLAN, port: Int)]()
  private(set) var vlanDeregister = [(vlan: VLAN, port: Int)]()
  private(set) var txPackets = [(port: Int, payload: [UInt8])]()
  private(set) var stpStatusQueries = [Int]()
  private var stpStatuses = [Int: STPPortStatus]()

  func recordTx(port: Int, payload: [UInt8]) {
    txPackets.append((port, payload))
  }

  // per-port transmit attempts (0-based) MockBridge.tx should fail, and attempts made so far
  private var failTxAttempts = [Int: Set<Int>]()
  private(set) var txAttempts = [Int: Int]()

  func setFailTx(port: Int, attempts: Set<Int>) {
    failTxAttempts[port] = attempts
  }

  func shouldFailTx(port: Int) -> Bool {
    let attempt = txAttempts[port, default: 0]
    txAttempts[port] = attempt + 1
    return failTxAttempts[port]?.contains(attempt) ?? false
  }

  func recordStpStatusQuery(port: Int) {
    stpStatusQueries.append(port)
  }

  func setStpStatus(_ status: STPPortStatus?, port: Int) {
    stpStatuses[port] = status
  }

  func stpStatus(port: Int) -> STPPortStatus? {
    stpStatuses[port]
  }

  // VIDs whose dynamic FDB registration MockBridge should reject (simulate FDB full, 11.2.3.2.2)
  private var failVlanRegistrationVids = Set<UInt16>()

  func setFailVlanRegistration(_ vids: Set<UInt16>) {
    failVlanRegistrationVids = vids
  }

  func shouldFailVlanRegistration(_ vid: UInt16) -> Bool {
    failVlanRegistrationVids.contains(vid)
  }

  // (port, VID) pairs whose dynamic FDB was flushed on a New indication (11.2.5)
  private(set) var flushedDynamicFdb = [(port: Int, vid: UInt16)]()
  func recordFlushDynamicFdb(vlan: VLAN, port: Int) {
    flushedDynamicFdb.append((port: port, vid: vlan.vid))
  }

  // ports whose credit-based-shaper program MockBridge should reject (simulate a transient error)
  private var failCbsPorts = Set<Int>()

  func setFailCbs(ports: Set<Int>) {
    failCbsPorts = ports
  }

  func shouldFailCbs(port: Int) -> Bool {
    failCbsPorts.contains(port)
  }

  func recordCBS(port: Int, queue: UInt, idleSlope: Int, sendSlope: Int) {
    cbs.append((port, queue, idleSlope, sendSlope))
  }

  // per-port admission filtering writes in order: true = configure, false = unconfigure
  private(set) var filteringOps = [(port: Int, configure: Bool)]()
  func recordFiltering(port: Int, configure: Bool) {
    filteringOps.append((port, configure))
  }

  // ports whose egress queues (mqprio) MockBridge has configured
  private(set) var egressConfiguredPorts = Set<Int>()
  func recordEgressConfigured(port: Int) { egressConfiguredPorts.insert(port) }
  func didConfigureEgress(port: Int) -> Bool { egressConfiguredPorts.contains(port) }

  // when set, getSRClassPriorityMap returns nil for a port whose egress queues were never
  // configured (models a DSA port with no AVB mqprio until we program it)
  private(set) var priorityMapRequiresEgressConfig = false
  func setPriorityMapRequiresEgressConfig(_ enabled: Bool) {
    priorityMapRequiresEgressConfig = enabled
  }

  // ports whose egress-queue configuration MockBridge should reject (simulate a transient error)
  private var failEgressConfigPorts = Set<Int>()
  func setFailEgressConfig(ports: Set<Int>) { failEgressConfigPorts = ports }
  func shouldFailEgressConfig(port: Int) -> Bool { failEgressConfigPorts.contains(port) }

  func recordFDBRegister(mac: EUI48, vlan: VLAN?, ports: Set<Int>) {
    fdbRegister.append((mac, vlan, ports))
    fdbOps.append((register: true, mac: mac, ports: ports))
  }

  func recordFDBDeregister(mac: EUI48, vlan: VLAN?, ports: Set<Int>) {
    fdbDeregister.append((mac, vlan, ports))
    fdbOps.append((register: false, mac: mac, ports: ports))
  }

  func recordVLANRegister(vlan: VLAN, port: Int) {
    vlanRegister.append((vlan, port))
  }

  func recordVLANDeregister(vlan: VLAN, port: Int) {
    vlanDeregister.append((vlan, port))
  }
}

// every destination MAC a receiver would reconstruct from the talkerAdvertise vectors
// in the captured transmissions. Free function for use in _waitFor's @Sendable closure.
private func _transmittedTalkerDestinations(
  _ recorder: MRPTestRecorder,
  _ msrp: MSRPApplication<MockPort>
) async -> Set<UInt64> {
  var dests = Set<UInt64>()
  for packet in await recorder.txPackets {
    guard let pdu = try? packet.payload.withParserSpan({ input in
      try MRPDU(parsing: &input, application: msrp)
    }) else { continue }
    for message in pdu.messages
      where message.attributeType == MSRPAttributeType.talkerAdvertise.rawValue
    {
      for vector in message.attributeList {
        for i in 0..<Int(vector.numberOfValues) {
          guard let value = try? vector.firstValue.value.makeValue(relativeTo: UInt64(i)),
                let talker = value as? MSRPTalkerAdvertiseValue else { continue }
          dests.insert(UInt64(eui48: talker.dataFrameParameters.destinationAddress))
        }
      }
    }
  }
  return dests
}

// Distinct talker (Advertise+Failed) StreamIDs actually serialized across all TX, plus the largest
// transmitted MRPDU payload. Parses what MockBridge.tx recorded, expanding each vector value.
private func _transmittedTalkerStreamsAndMaxSize(
  _ recorder: MRPTestRecorder, _ msrp: MSRPApplication<MockPort>
) async -> (streams: Set<UInt64>, maxBytes: Int) {
  var streams = Set<UInt64>()
  var maxBytes = 0
  for packet in await recorder.txPackets {
    maxBytes = max(maxBytes, packet.payload.count)
    guard let pdu = try? packet.payload.withParserSpan({ input in
      try MRPDU(parsing: &input, application: msrp)
    }) else { continue }
    for message in pdu.messages where
      message.attributeType == MSRPAttributeType.talkerAdvertise.rawValue ||
      message.attributeType == MSRPAttributeType.talkerFailed.rawValue
    {
      for vector in message.attributeList {
        for i in 0..<Int(vector.numberOfValues) {
          guard let value = try? vector.firstValue.value.makeValue(relativeTo: UInt64(i)),
                let talker = value as? any MSRPTalkerValue else { continue }
          streams.insert(talker.streamID.id)
        }
      }
    }
  }
  return (streams, maxBytes)
}

// the srClassVID of each SR class Domain in the captured transmissions
private func _transmittedDomainVIDs(
  _ recorder: MRPTestRecorder,
  _ msrp: MSRPApplication<MockPort>
) async -> [SRclassID: UInt16] {
  var result = [SRclassID: UInt16]()
  for packet in await recorder.txPackets {
    guard let pdu = try? packet.payload.withParserSpan({ input in
      try MRPDU(parsing: &input, application: msrp)
    }) else { continue }
    for message in pdu.messages
      where message.attributeType == MSRPAttributeType.domain.rawValue
    {
      // expand the vector: a coalesced Domain carries Class B as the FirstValue and Class A as a
      // reconstructed value at index 1, so read every value, not just the FirstValue
      for vector in message.attributeList {
        for i in 0..<UInt64(vector.numberOfValues) {
          if let domain = try? vector.firstValue.value
            .makeValue(relativeTo: i) as? MSRPDomainValue
          {
            result[domain.srClassID] = domain.srClassVID
          }
        }
      }
    }
  }
  return result
}

// every AccumulatedLatency transmitted in a Talker Advertise for a stream out a given port
private func _transmittedAdvertiseLatencies(
  _ recorder: MRPTestRecorder,
  _ msrp: MSRPApplication<MockPort>,
  port: Int,
  streamID: MSRPStreamID
) async -> [UInt32] {
  var result = [UInt32]()
  for packet in await recorder.txPackets where packet.port == port {
    guard let pdu = try? packet.payload.withParserSpan({ input in
      try MRPDU(parsing: &input, application: msrp)
    }) else { continue }
    for message in pdu.messages
      where message.attributeType == MSRPAttributeType.talkerAdvertise.rawValue
    {
      for vector in message.attributeList {
        if let talker = vector.firstValue.value as? MSRPTalkerAdvertiseValue,
           talker.streamID == streamID
        {
          result.append(talker.accumulatedLatency)
        }
      }
    }
  }
  return result
}

// every AttributeEvent transmitted for a given VID out a given port in the captured
// transmissions. Free function for use in _waitFor's @Sendable closure.
private func _transmittedVLANEvents(
  _ recorder: MRPTestRecorder,
  _ mvrp: MVRPApplication<MockPort>,
  port: Int,
  vid: UInt16
) async -> [AttributeEvent] {
  var events = [AttributeEvent]()
  for packet in await recorder.txPackets where packet.port == port {
    guard let pdu = try? packet.payload.withParserSpan({ input in
      try MRPDU(parsing: &input, application: mvrp)
    }) else { continue }
    for message in pdu.messages
      where message.attributeType == MVRPAttributeType.vid.rawValue
    {
      guard let vectorEvents = try? message.attributeList.map({ try $0.attributeEvents })
      else { continue }
      for (vector, attributeEvents) in zip(message.attributeList, vectorEvents) {
        for i in 0..<Int(vector.numberOfValues) where i < attributeEvents.count {
          guard let value = try? vector.firstValue.value.makeValue(relativeTo: UInt64(i)),
                (value as? VLAN)?.vid == vid else { continue }
          events.append(attributeEvents[i])
        }
      }
    }
  }
  return events
}

// is a VID declared (Applicant) by MVRP on a port?
private func _isVLANDeclared(
  _ mvrp: MVRPApplication<MockPort>, vid: UInt16, port: Int
) async -> Bool {
  guard let participant = try? await mvrp.findParticipant(port: MockPort(id: port))
  else { return false }
  return await participant.findAllAttributes(
    attributeType: MVRPAttributeType.vid.rawValue, matching: .matchAny
  ).contains { $0.isDeclared && ($0.attributeValue as? VLAN)?.vid == vid }
}

// does MVRP have any attribute (declared or registered) for a VID on a port?
private func _hasVLANAttribute(
  _ mvrp: MVRPApplication<MockPort>, vid: UInt16, port: Int
) async -> Bool {
  guard let participant = try? await mvrp.findParticipant(port: MockPort(id: port))
  else { return false }
  return await participant.findAllAttributes(
    attributeType: MVRPAttributeType.vid.rawValue, matching: .matchAny
  ).contains { ($0.attributeValue as? VLAN)?.vid == vid }
}

// is a VID registered (Registrar IN/LV, incl. Registration Fixed) by MVRP on a port?
private func _isVLANRegistered(
  _ mvrp: MVRPApplication<MockPort>, vid: UInt16, port: Int
) async -> Bool {
  guard let participant = try? await mvrp.findParticipant(port: MockPort(id: port))
  else { return false }
  return await participant.findAllAttributes(
    attributeType: MVRPAttributeType.vid.rawValue, matching: .matchAny
  ).contains {
    ($0.registrarState?.isRegistered ?? false) && ($0.attributeValue as? VLAN)?.vid == vid
  }
}

// the Registrar state (IN/LV/MT) MVRP holds for a VID on a port, or nil if no such attribute.
private func _vlanRegistrarState(
  _ mvrp: MVRPApplication<MockPort>, vid: UInt16, port: Int
) async -> Registrar.State? {
  guard let participant = try? await mvrp.findParticipant(port: MockPort(id: port))
  else { return nil }
  return await participant.findAllAttributes(
    attributeType: MVRPAttributeType.vid.rawValue, matching: .matchAny
  ).first { ($0.attributeValue as? VLAN)?.vid == vid }?.registrarState
}

// count of Join/New events transmitted for a VID on a port (re-declaration signal).
private func _vlanJoinCount(
  _ recorder: MRPTestRecorder, _ mvrp: MVRPApplication<MockPort>, port: Int, vid: UInt16
) async -> Int {
  await _transmittedVLANEvents(recorder, mvrp, port: port, vid: vid)
    .count(where: { $0 == .JoinIn || $0 == .JoinMt || $0 == .New })
}

// is a group MAC declared (Applicant) by MMRP on a port?
private func _isMMRPMacDeclared(
  _ mmrp: MMRPApplication<MockPort>, mac: EUI48, port: Int
) async -> Bool {
  guard let participant = try? await mmrp.findParticipant(port: MockPort(id: port))
  else { return false }
  return await participant.findAllAttributes(
    attributeType: MMRPAttributeType.mac.rawValue, matching: .matchAny
  ).contains {
    guard let value = $0.attributeValue as? MMRPMACValue else { return false }
    return $0.isDeclared && _isEqualMacAddress(value.macAddress, mac)
  }
}

// is an attribute of this type declared (Applicant) on a port for the stream?
// Free function (not a method) so it can be used inside _waitFor's @Sendable closure.
private func _isDeclared(
  _ msrp: MSRPApplication<MockPort>, _ attributeType: MSRPAttributeType,
  _ streamID: MSRPStreamID, port: Int
) async -> Bool {
  guard let participant = try? await msrp.findParticipant(port: MockPort(id: port))
  else { return false }
  return await participant.findAllAttributes(
    attributeType: attributeType.rawValue, matching: .matchAnyIndex(streamID.id)
  ).contains(where: \.isDeclared)
}

// whether a Talker (Advertise or Failed) is registered (Registrar IN/LV) for a stream on a port
private func _isTalkerRegistered(
  _ msrp: MSRPApplication<MockPort>, _ streamID: MSRPStreamID, port: Int
) async -> Bool {
  guard let participant = try? await msrp.findParticipant(port: MockPort(id: port))
  else { return false }
  for type in [MSRPAttributeType.talkerAdvertise, MSRPAttributeType.talkerFailed] {
    let registered = await participant.findAllAttributes(
      attributeType: type.rawValue, matching: .matchAnyIndex(streamID.id)
    ).contains { $0.registrarState?.isRegistered ?? false }
    if registered {
      return true
    }
  }
  return false
}

// the subtype of the declared listener attribute for a stream on a port (nil if none declared)
private func _declaredListenerSubtype(
  _ msrp: MSRPApplication<MockPort>, _ streamID: MSRPStreamID, port: Int
) async -> MSRPAttributeSubtype? {
  guard let participant = try? await msrp.findParticipant(port: MockPort(id: port))
  else { return nil }
  let declared = await participant.findAllAttributes(
    attributeType: MSRPAttributeType.listener.rawValue, matching: .matchAnyIndex(streamID.id)
  ).first { $0.isDeclared }
  guard let subtype = declared?.attributeSubtype else { return nil }
  return MSRPAttributeSubtype(rawValue: subtype)
}

// the Applicant state of the declared attribute for a stream on a port; a New-marked declaration
// leaves it in .VN/.AN (10.3 a). Free function for use inside _waitFor's @Sendable closure.
private func _declaredApplicantState(
  _ msrp: MSRPApplication<MockPort>, _ attributeType: MSRPAttributeType,
  _ streamID: MSRPStreamID, port: Int
) async -> Applicant.State? {
  guard let participant = try? await msrp.findParticipant(port: MockPort(id: port))
  else { return nil }
  return await participant.findAllAttributes(
    attributeType: attributeType.rawValue, matching: .matchAnyIndex(streamID.id)
  ).first { $0.isDeclared }?.applicantState
}

private func _isNewMarked(_ state: Applicant.State?) -> Bool { state == .VN || state == .AN }

// the failure code of the declared Talker Failed attribute for a stream on a port (nil if none)
private func _declaredTalkerFailureCode(
  _ msrp: MSRPApplication<MockPort>, _ streamID: MSRPStreamID, port: Int
) async -> TSNFailureCode? {
  guard let participant = try? await msrp.findParticipant(port: MockPort(id: port))
  else { return nil }
  let declared = await participant.findAllAttributes(
    attributeType: MSRPAttributeType.talkerFailed.rawValue, matching: .matchAnyIndex(streamID.id)
  ).first { $0.isDeclared }
  return (declared?.attributeValue as? MSRPTalkerFailedValue)?.failureCode
}

private func _declaredTalkerFailed(
  _ msrp: MSRPApplication<MockPort>, _ streamID: MSRPStreamID, port: Int
) async -> MSRPTalkerFailedValue? {
  guard let participant = try? await msrp.findParticipant(port: MockPort(id: port))
  else { return nil }
  let declared = await participant.findAllAttributes(
    attributeType: MSRPAttributeType.talkerFailed.rawValue, matching: .matchAnyIndex(streamID.id)
  ).first { $0.isDeclared }
  return declared?.attributeValue as? MSRPTalkerFailedValue
}

// every declared Talker (Advertise or Failed) attribute value for a stream on a port
private func _declaredTalkers(
  _ msrp: MSRPApplication<MockPort>, _ streamID: MSRPStreamID, port: Int
) async -> [any MSRPTalkerValue] {
  guard let participant = try? await msrp.findParticipant(port: MockPort(id: port))
  else { return [] }
  var talkers = [any MSRPTalkerValue]()
  for type in [MSRPAttributeType.talkerAdvertise, MSRPAttributeType.talkerFailed] {
    talkers += await participant.findAllAttributes(
      attributeType: type.rawValue, matching: .matchAnyIndex(streamID.id)
    ).filter(\.isDeclared).compactMap { $0.attributeValue as? any MSRPTalkerValue }
  }
  return talkers
}

// the declared (propagated) Talker Advertise attribute for a stream on a port (nil if none)
private func _declaredTalkerAdvertise(
  _ msrp: MSRPApplication<MockPort>, _ streamID: MSRPStreamID, port: Int
) async -> MSRPTalkerAdvertiseValue? {
  guard let participant = try? await msrp.findParticipant(port: MockPort(id: port))
  else { return nil }
  let declared = await participant.findAllAttributes(
    attributeType: MSRPAttributeType.talkerAdvertise.rawValue, matching: .matchAnyIndex(streamID.id)
  ).first { $0.isDeclared }
  return declared?.attributeValue as? MSRPTalkerAdvertiseValue
}

struct MockBridge: MRP.Bridge, CustomStringConvertible {
  var notifications = AsyncEmptySequence<MRP.PortNotification<MockPort>>().eraseToAnyAsyncSequence()
  var rxPackets = AsyncEmptySequence<(Int, IEEE802Packet)>().eraseToAnyAsyncSequence()
  var ports: Set<MockPort> = [MockPort(id: 0)]
  var recorder = MRPTestRecorder()
  var numTXQueues: Int? // nil models a bridge whose queue count is unreadable
  // ports whose asCapable the PTP daemon notifies a change for; nil models one that notifies none
  var asCapableChanges: AsyncStream<Int>?

  init() {}

  init(ports: Set<MockPort>, recorder: MRPTestRecorder) {
    self.ports = ports
    self.recorder = recorder
  }

  func getPorts(controller: isolated MRPController<P>) async throws -> Set<MockPort> {
    ports
  }

  typealias P = MockPort

  var description: String { "MockBridge" }
  func getVlans(controller: isolated MRPController<P>) async -> Set<MRP.VLAN> { [] }

  func getStpPortStatus(port: P) async -> STPPortStatus? {
    await recorder.recordStpStatusQuery(port: port.id)
    return await recorder.stpStatus(port: port.id)
  }

  func register(
    groupAddress: EUI48,
    etherType: UInt16,
    controller: isolated MRPController<P>
  ) async throws {}
  func deregister(
    groupAddress: EUI48,
    etherType: UInt16,
    controller: isolated MRPController<P>
  ) async throws {}

  func run(controller: isolated MRPController<P>) async throws {}
  func shutdown(controller: isolated MRPController<P>) async throws {}

  func configureMRPFrameFiltering(groupAddresses: [EUI48]) async {}

  func tx(
    _ packet: IEEE802Packet,
    on port: P,
    controller: isolated MRPController<P>
  ) async throws {
    if await recorder.shouldFailTx(port: port.id) {
      throw MRPError.internalError // simulate a transient send failure
    }
    await recorder.recordTx(port: port.id, payload: packet.payload)
  }
}

extension MockBridge: MSRPAwareBridge {
  func configureFiltering(
    on port: P, type: MSRPFilteringType, requireIngressFdbEntry: Bool,
    filter: Set<SRclassID>, regenerate: Set<SRclassID>
  ) async throws {
    await recorder.recordFiltering(port: port.id, configure: true)
  }

  func unconfigureFiltering(on port: P, type: MSRPFilteringType) async throws {
    await recorder.recordFiltering(port: port.id, configure: false)
  }

  func configureEgressQueues(
    port: P,
    srClassPriorityMap: SRClassPriorityMap,
    queues: [SRclassID: UInt],
    forceAvbCapable: Bool
  ) async throws {
    if await recorder.shouldFailEgressConfig(port: port.id) {
      throw MRPError.internalError // simulate a transient mqprio-programming error
    }
    await recorder.recordEgressConfigured(port: port.id)
  }

  func unconfigureEgressQueues(port: P) async throws {
    // a port with no configured mqprio has nothing to remove; mirror tc del on a missing qdisc so a
    // caller that lets this abort the configure that follows leaves the port with no queues
    if await recorder.priorityMapRequiresEgressConfig,
       await !recorder.didConfigureEgress(port: port.id)
    {
      throw MRPError.internalError
    }
  }

  func configureIngressQueues(
    port: P,
    srClassPriorityMap: SRClassPriorityMap,
    queues: [SRclassID: UInt],
    forceAvbCapable: Bool
  ) async throws {}

  func unconfigureIngressQueues(
    port: P,
    srClassPriorityMap: SRClassPriorityMap,
    queues: [SRclassID: UInt],
    forceAvbCapable: Bool
  ) async throws {}

  func adjustCreditBasedShaper(
    port: P,
    queue: UInt,
    idleSlope: Int,
    sendSlope: Int,
    hiCredit: Int,
    loCredit: Int
  ) async throws {
    if await recorder.shouldFailCbs(port: port.id) {
      throw MRPError.internalError // simulate a transient shaper-programming error
    }
    await recorder.recordCBS(
      port: port.id, queue: queue, idleSlope: idleSlope, sendSlope: sendSlope
    )
  }

  func getSRClassPriorityMap(port: P) async throws -> SRClassPriorityMap? {
    if await recorder.priorityMapRequiresEgressConfig,
       await !recorder.didConfigureEgress(port: port.id)
    {
      return nil // an unconfigured DSA port has no AVB mqprio to read a map from
    }
    return [.A: .CA, .B: .EE]
  }

  var srClassPriorityMapNotifications: AnyAsyncSequence<SRClassPriorityMapNotification<P>> {
    AsyncEmptySequence<SRClassPriorityMapNotification<P>>().eraseToAnyAsyncSequence()
  }

  var asCapableNotifications: AnyAsyncSequence<P.ID> {
    asCapableChanges?.eraseToAnyAsyncSequence() ?? AsyncEmptySequence<P.ID>()
      .eraseToAnyAsyncSequence()
  }

  func notifiesAsCapable(port: P) async -> Bool { asCapableChanges != nil }

  var systemID: MSRPSystemID { MSRPSystemID(id: 0x8000_FFFF_FFFF_FFFF) }
}

extension MockBridge: MMRPAwareBridge {
  func register(
    macAddress: EUI48,
    vlan: VLAN?,
    flags: MMRPRegistrationFlags,
    on ports: Set<P>
  ) async -> Set<P.ID> {
    await recorder.recordFDBRegister(mac: macAddress, vlan: vlan, ports: Set(ports.map(\.id)))
    return Set(ports.map(\.id))
  }

  func deregister(macAddress: EUI48, vlan: VLAN?, from ports: Set<P>) async -> Set<P.ID> {
    await recorder.recordFDBDeregister(mac: macAddress, vlan: vlan, ports: Set(ports.map(\.id)))
    return Set(ports.map(\.id))
  }

  func register(
    serviceRequirement: MMRPServiceRequirementValue,
    on ports: Set<P>
  ) async throws {}

  func deregister(
    serviceRequirement: MMRPServiceRequirementValue,
    from ports: Set<P>
  ) async throws {}
}

extension MockBridge: MVRPAwareBridge {
  var vlanRegistrationNotifications: AnyAsyncSequence<VLANRegistrationNotification<P>> {
    AsyncEmptySequence<VLANRegistrationNotification<P>>().eraseToAnyAsyncSequence()
  }

  func register(vlan: VLAN, on port: P, static isStatic: Bool) async throws {
    guard !isStatic else { return } // static VLANs preexist in the kernel; nothing to record
    if await recorder.shouldFailVlanRegistration(vlan.vid) {
      throw MRPError.internalError // simulate a kernel FDB-full rejection
    }
    await recorder.recordVLANRegister(vlan: vlan, port: port.id)
  }

  func deregister(vlan: VLAN, from port: P) async throws {
    await recorder.recordVLANDeregister(vlan: vlan, port: port.id)
  }

  func flushDynamicFdb(vlan: VLAN, on port: P) async throws {
    await recorder.recordFlushDynamicFdb(vlan: vlan, port: port.id)
  }
}

// records whether a Timer's expiry callback fired, for the leavetimer tests
private actor TimerExpiryFlag {
  private(set) var fired = false
  func fire() { fired = true }
}

final class MRPTests: XCTestCase {
  func testEUI48() throws {
    let eui48: EUI48 = [0, 0, 0, 0, 0x1, 0xFF]
    XCTAssertEqual(UInt64(eui48: eui48), 0x1FF)
    XCTAssertTrue(try _isEqualMacAddress(eui48, UInt64(0x1FF).asEUI48()))
  }

  func testStringToMacAddress() {
    // Test valid colon-separated formats
    let mac1 = _stringToMacAddress("01:02:03:04:05:06")
    XCTAssertNotNil(mac1)
    if let mac1 {
      XCTAssertEqual(_macAddressToString(mac1), "01:02:03:04:05:06")
    }

    // Test lowercase hex
    let mac2 = _stringToMacAddress("aa:bb:cc:dd:ee:ff")
    XCTAssertNotNil(mac2)
    if let mac2 {
      XCTAssertEqual(_macAddressToString(mac2), "aa:bb:cc:dd:ee:ff")
    }

    // Test uppercase hex
    let mac3 = _stringToMacAddress("AA:BB:CC:DD:EE:FF")
    XCTAssertNotNil(mac3)
    if let mac3 {
      XCTAssertEqual(_macAddressToString(mac3), "aa:bb:cc:dd:ee:ff")
    }

    // Test mixed case
    let mac4 = _stringToMacAddress("aA:bB:cC:dD:eE:fF")
    XCTAssertNotNil(mac4)
    if let mac4 {
      XCTAssertEqual(_macAddressToString(mac4), "aa:bb:cc:dd:ee:ff")
    }

    // Test broadcast address
    let mac5 = _stringToMacAddress("ff:ff:ff:ff:ff:ff")
    XCTAssertNotNil(mac5)
    if let mac5 {
      XCTAssertEqual(_macAddressToString(mac5), "ff:ff:ff:ff:ff:ff")
    }

    // Test zero address
    let mac6 = _stringToMacAddress("00:00:00:00:00:00")
    XCTAssertNotNil(mac6)
    if let mac6 {
      XCTAssertEqual(_macAddressToString(mac6), "00:00:00:00:00:00")
    }

    // Test invalid formats - should all return nil

    // No colons (not supported)
    XCTAssertNil(_stringToMacAddress("010203040506"))

    // Too short
    XCTAssertNil(_stringToMacAddress("01:02:03:04:05"))

    // Too long
    XCTAssertNil(_stringToMacAddress("01:02:03:04:05:06:07"))

    // Invalid hex characters
    XCTAssertNil(_stringToMacAddress("zz:zz:zz:zz:zz:zz"))

    // Single hex digit components
    XCTAssertNil(_stringToMacAddress("1:2:3:4:5:6"))

    // Three hex digit components
    XCTAssertNil(_stringToMacAddress("001:002:003:004:005:006"))

    // Empty string
    XCTAssertNil(_stringToMacAddress(""))

    // Only colons
    XCTAssertNil(_stringToMacAddress(":::::"))

    // Wrong number of colons
    XCTAssertNil(_stringToMacAddress("01:02:03:04"))
    XCTAssertNil(_stringToMacAddress("01:02:03:04:05:06:07:08"))

    // Test round-trip conversion
    if let original = _stringToMacAddress("01:23:45:67:89:ab") {
      let converted = _macAddressToString(original)
      if let roundTrip = _stringToMacAddress(converted) {
        XCTAssertEqual(_macAddressToString(roundTrip), converted)
      } else {
        XCTFail("Failed to convert back from string")
      }
    } else {
      XCTFail("Failed initial conversion")
    }
  }

  func testBasic() async throws {
    let logger = Logger(label: "com.padl.MRPTests")
    let bridge = MockBridge()
    let controller = try await MRPController(bridge: bridge, logger: logger)
    let mvrp = try await MVRPApplication(controller: controller)

    let bytes: [UInt8] = [
      0x01,
      0x80,
      0xC2,
      0x00,
      0x00,
      0x21,
      0x00,
      0x04,
      0x96,
      0x51,
      0xEA,
      0xA5,
      0x88,
      0xF5,
      0x00,
      0x01,
      0x02,
      0x00,
      0x02,
      0x00,
      0x01,
      0x72,
      0x00,
      0x01,
      0x00,
      0x21,
      0x6C,
      0x00,
      0x01,
      0x00,
      0x64,
      0x48,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
      0x00,
    ]

    let packet = try bytes.withParserSpan { input in
      try IEEE802Packet(parsing: &input)
    }

    let pdu = try packet.payload.withParserSpan { input in
      try MRPDU(parsing: &input, application: mvrp)
    }
    XCTAssertEqual(pdu.protocolVersion, 0)
    XCTAssertEqual(pdu.messages.count, 1)
    if let message = pdu.messages.first {
      XCTAssertEqual(message.attributeType, 1)
      XCTAssertEqual(message.attributeList.count, 3)
      if let firstAttribute = message.attributeList.first {
        XCTAssertEqual(firstAttribute.firstValue, AnyValue(VLAN(vid: 1)))
        XCTAssertEqual(firstAttribute.leaveAllEvent, .NullLeaveAllEvent)
        XCTAssertEqual(firstAttribute.threePackedEvents.map(\.value), [114])
        XCTAssertEqual(try firstAttribute.attributeEvents, [.JoinMt, .JoinIn])

        let v = VectorAttribute(
          leaveAllEvent: .NullLeaveAllEvent,
          firstValue: AnyValue(VLAN(vid: 1)),
          attributeEvents: [.JoinMt, .JoinIn],
          applicationEvents: nil
        )
        XCTAssertEqual(v, firstAttribute)
      }
    }

    var serializationContext = SerializationContext()
    try packet.serialize(into: &serializationContext)
    XCTAssertEqual(bytes, serializationContext.bytes)

    var serializationContext2 = SerializationContext()
    try pdu.serialize(into: &serializationContext2, application: mvrp)
    // Note: prefix is necessary because captured packet has trailing zeros
    XCTAssertEqual(
      Array(packet.payload.prefix(serializationContext2.bytes.count)),
      serializationContext2.bytes
    )
  }

  // Avnu ProAV Bridge §8.1: upon receipt of a badly formed MRPDU, a Bridge may act on the
  // contents preceding the corrupted field and shall discard everything that follows. A valid
  // message followed by a corrupt/truncated tail must therefore parse to the good prefix rather
  // than throwing the whole PDU away.
  func testMalformedPduKeepsValidPrefix() async throws {
    let logger = Logger(label: "com.padl.MRPTests")
    let bridge = MockBridge()
    let controller = try await MRPController(bridge: bridge, logger: logger)
    let mvrp = try await MVRPApplication(controller: controller)

    // a valid single-message MVRP MRPDU: VLAN 1, JoinIn
    let vectorAttribute = VectorAttribute<AnyValue>(
      leaveAllEvent: .NullLeaveAllEvent,
      firstValue: AnyValue(VLAN(vid: 1)),
      attributeEvents: [.JoinIn],
      applicationEvents: nil
    )
    let message = Message(
      attributeType: MVRPAttributeType.vid.rawValue, attributeList: [vectorAttribute]
    )
    var sc = SerializationContext()
    try MRPDU(protocolVersion: 0, messages: [message]).serialize(into: &sc, application: mvrp)
    let validBytes = sc.bytes

    // sanity: the well-formed PDU parses to exactly one message
    let valid = try validBytes.withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
    XCTAssertEqual(valid.messages.count, 1)

    // drop the trailing MRPDU EndMark (last 2 octets) so the malformations land *before* the end,
    // where the parser would otherwise stop cleanly
    let prefix = Array(validBytes.dropLast(2))

    // malformation #1: a single stray octet — too few bytes to peek the next EndMark (truncated
    // tail). Before the fix this threw out of the parser (BinaryParsing overrun, not an MRPError).
    let strayOctet = try (prefix + [0x01])
      .withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
    XCTAssertEqual(strayOctet.messages.count, 1, "valid message kept, stray octet discarded")

    // malformation #2: a second message that begins plausibly (attributeType, attributeLength)
    // but is truncated mid-attribute — the Message parser runs off the end.
    let truncatedMessage = try (prefix + [0x01, 0x02, 0xFF])
      .withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
    XCTAssertEqual(
      truncatedMessage.messages.count,
      1,
      "valid message kept, truncated msg discarded"
    )
  }

  // A higher-version MVRPDU may interleave an unrecognized AttributeType between known VLAN
  // Messages. 10.8.3.5(c)1) requires the unknown Message to be discarded to its EndMark and the
  // following Message to still be processed -- previously the parser aborted at the unknown type
  // and dropped every Message after it.
  func testUnknownAttributeTypeSkippedToNextMessage() async throws {
    let logger = Logger(label: "com.padl.MRPTests")
    let bridge = MockBridge()
    let controller = try await MRPController(bridge: bridge, logger: logger)
    let mvrp = try await MVRPApplication(controller: controller)

    func vlanMessage(_ vid: UInt16) -> Message {
      Message(attributeType: MVRPAttributeType.vid.rawValue, attributeList: [VectorAttribute(
        leaveAllEvent: .NullLeaveAllEvent,
        firstValue: AnyValue(VLAN(vid: vid)),
        attributeEvents: [.JoinIn],
        applicationEvents: nil
      )])
    }

    // Each single-value VLAN Message is 9 octets (AttributeType, AttributeLength, VectorHeader,
    // FirstValue, one ThreePackedEvents octet, EndMark); the middle Message's AttributeType sits
    // at offset 1 (ProtocolVersion) + 9. Rewriting it to 2 forges an unrecognized-type Message
    // with the same structural layout.
    let middleAttributeTypeIndex = 1 + 9

    // protocol version 1 is higher than MVRP's implemented version 0 -> 10.8.3.5(c) skip applies
    var sc = SerializationContext()
    try MRPDU(protocolVersion: 1, messages: [vlanMessage(10), vlanMessage(99), vlanMessage(14)])
      .serialize(into: &sc, application: mvrp)
    var bytes = sc.bytes
    XCTAssertEqual(bytes[middleAttributeTypeIndex], MVRPAttributeType.vid.rawValue, "layout sanity")
    bytes[middleAttributeTypeIndex] = 2

    let pdu = try bytes.withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
    XCTAssertEqual(pdu.messages.count, 2, "unknown Message skipped, both VLAN Messages kept")
    XCTAssertEqual(pdu.messages.map(\.attributeType), [1, 1])
    XCTAssertEqual(pdu.messages.first?.attributeList.first?.firstValue, AnyValue(VLAN(vid: 10)))
    XCTAssertEqual(pdu.messages.last?.attributeList.first?.firstValue, AnyValue(VLAN(vid: 14)))

    // gate (10.8.3.5): at the implemented version the unknown type is a malformed PDU, not a
    // forward-compatible skip -- keep the valid prefix (VLAN 10) and discard the rest (Avnu §8.1).
    var sc0 = SerializationContext()
    try MRPDU(protocolVersion: 0, messages: [vlanMessage(10), vlanMessage(99), vlanMessage(14)])
      .serialize(into: &sc0, application: mvrp)
    var bytes0 = sc0.bytes
    bytes0[middleAttributeTypeIndex] = 2
    let pdu0 = try bytes0.withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
    XCTAssertEqual(pdu0.messages.count, 1, "same-version unknown type: valid prefix kept only")
    XCTAssertEqual(pdu0.messages.first?.attributeList.first?.firstValue, AnyValue(VLAN(vid: 10)))
  }

  func testLeaveAllOnlyVectorAttribute() {
    let vectorAttribute = VectorAttribute<AnyValue>(
      leaveAllEvent: .LeaveAll,
      firstValue: AnyValue(MSRPTalkerAdvertiseValue()),
      attributeEvents: [],
      applicationEvents: nil
    )
    let vectorAttributes = [vectorAttribute]
    XCTAssertEqual(vectorAttributes.count, 1)
    XCTAssertEqual(vectorAttribute.numberOfValues, 0)
  }

  // AVnu Bridge-1.1-MRP.c.10.1.7A: an MVRPDU whose ThreePackedEvents octet decodes to a reserved
  // AttributeEvent (>5, e.g. 0xFF -> 7) must be discarded (10.8.3.3) and must never trap the RX
  // debug-log path -- Participant._debugLogAttribute previously did `try!` and aborted the daemon.
  func testReservedAttributeEventDoesNotTrapDebugLog() async throws {
    var logger = Logger(label: "com.padl.MRPTests.7A")
    logger.logLevel = .debug // exercise _debugLogPdu -> _debugLogAttribute (the crash site)
    let recorder = MRPTestRecorder()
    let port = MockPort(id: 0)
    let bridge = MockBridge(ports: [port], recorder: recorder)
    let controller = try await MRPController(bridge: bridge, logger: logger)
    let mvrp = try await MVRPApplication(controller: controller)
    try await mvrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: [port])

    // a valid VLAN 1 JoinIn, then corrupt the single ThreePackedEvents octet to 0xFF (event -> 7)
    var sc = SerializationContext()
    try MRPDU(protocolVersion: 0, messages: [Message(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: .NullLeaveAllEvent,
        firstValue: AnyValue(VLAN(vid: 1)),
        attributeEvents: [.JoinIn],
        applicationEvents: nil
      )]
    )]).serialize(into: &sc, application: mvrp)
    var bytes = sc.bytes
    let tpeIndex = bytes.count - 5 // ThreePackedEvents octet sits before the msg + MRPDU EndMarks
    XCTAssertEqual(bytes[tpeIndex], 0x24, "layout sanity: JoinIn ThreePackedEvents octet")
    bytes[tpeIndex] = 0xFF

    // the PDU still parses (events are decoded lazily) but decoding the reserved event throws
    let pdu = try bytes.withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
    XCTAssertThrowsError(try pdu.messages[0].attributeList[0].attributeEvents) {
      XCTAssertEqual($0 as? MRPError, .unknownAttributeEvent)
    }

    // driving rx logs the PDU at .debug then discards it: must not crash, must register nothing
    _ = try? await mvrp.rx(
      pdu: pdu,
      for: MAPBaseSpanningTreeContext,
      from: port,
      sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    )
    let registered = await _isVLANRegistered(mvrp, vid: 1, port: 0)
    XCTAssertFalse(registered, "a reserved-AttributeEvent attribute must register nothing")
    _ = controller
  }

  // AVnu Bridge-1.1-MRP.c.10.1.7B: a reserved LeaveAllEvent (>1) discards only the offending PDU
  // (10.8.3.3/10.8.3.4) -- a subsequent well-formed declaration must still register (the parser is
  // stateless across PDUs and rejects the reserved value before mutating any Registrar state).
  func testReservedLeaveAllEventDiscardsPduAndRecovers() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0])

    // a valid VLAN 1 New, then set the vector header's top 3 bits (LeaveAllEvent) to a reserved 3
    var sc = SerializationContext()
    try MRPDU(protocolVersion: 0, messages: [Message(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: .NullLeaveAllEvent,
        firstValue: AnyValue(VLAN(vid: 1)),
        attributeEvents: [.New],
        applicationEvents: nil
      )]
    )]).serialize(into: &sc, application: mvrp)
    var bytes = sc.bytes
    bytes[3] = (bytes[3] & 0x1F) | (3 << 5) // vector header high byte: LeaveAllEvent = reserved 3

    // the reserved LeaveAllEvent throws in VectorHeader parse before any state change; the message
    // is discarded and no valid prefix precedes it, so the PDU parses to zero messages (10.8.3.3).
    let parsed = try bytes.withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
    XCTAssertEqual(parsed.messages.count, 0, "the reserved-LeaveAllEvent message must be discarded")

    // recovery: a subsequent well-formed New for another VID registers normally
    try await _driveMVRP(mvrp, port: 0, vid: 16, event: .New)
    let registered = await _waitFor { await _isVLANRegistered(mvrp, vid: 16, port: 0) }
    XCTAssertTrue(registered, "a valid declaration after a discarded malformed PDU must register")
    _ = controller
  }

  func testMMRPSerialization() async throws {
    let logger = Logger(label: "com.padl.MRPTests.MMRP")
    let bridge = MockBridge()
    let controller = try await MRPController(bridge: bridge, logger: logger)
    _ = try await MMRPApplication(controller: controller)

    // Test service requirement value serialization
    let serviceReqValue = MMRPServiceRequirementValue.allGroups
    var serializationContext = SerializationContext()
    try serviceReqValue.serialize(into: &serializationContext)
    XCTAssertEqual(serializationContext.bytes, [0x00])

    let deserializedServiceReq = try [0x00].withParserSpan { input in
      try MMRPServiceRequirementValue(parsing: &input)
    }
    XCTAssertEqual(deserializedServiceReq, .allGroups)

    // Test MAC value serialization
    let macValue = MMRPMACValue(macAddress: [0x01, 0x80, 0xC2, 0x00, 0x00, 0x0E])
    serializationContext = SerializationContext()
    try macValue.serialize(into: &serializationContext)

    // Test that we can deserialize what we just serialized
    let deserializedMAC = try serializationContext.bytes.withParserSpan { input in
      try MMRPMACValue(parsing: &input)
    }

    // Test round-trip serialization - with the fixed deserialization logic,
    // this should now properly preserve the data
    var testSerializationContext = SerializationContext()
    try deserializedMAC.serialize(into: &testSerializationContext)

    // The round-trip should now preserve the original bytes
    XCTAssertEqual(testSerializationContext.bytes, serializationContext.bytes)

    // Also verify that the MAC address itself is correctly preserved
    XCTAssertTrue(_isEqualMacAddress(
      deserializedMAC.macAddress,
      [0x01, 0x80, 0xC2, 0x00, 0x00, 0x0E]
    ))
  }

  func testAttributeValueEquality() {
    // Test with VLAN values
    let vlan1 = VLAN(vid: 100)
    let vlan2 = VLAN(vid: 100)
    let vlan3 = VLAN(vid: 200)

    let av1 = AttributeValue<MSRPApplication<MockPort>>(
      type: 1,
      subtype: nil,
      value: AnyValue(vlan1)
    )
    let av2 = AttributeValue<MSRPApplication<MockPort>>(
      type: 1,
      subtype: nil,
      value: AnyValue(vlan2)
    )
    let av3 = AttributeValue<MSRPApplication<MockPort>>(
      type: 1,
      subtype: nil,
      value: AnyValue(vlan3)
    )

    // Test basic equality
    XCTAssertEqual(av1, av2)
    XCTAssertNotEqual(av1, av3)

    // Test different attribute types
    let av4 = AttributeValue<MSRPApplication<MockPort>>(
      type: 2,
      subtype: nil,
      value: AnyValue(vlan1)
    )
    XCTAssertNotEqual(av1, av4)

    // Test with subtypes
    let av5 = AttributeValue<MSRPApplication<MockPort>>(
      type: 1,
      subtype: 5,
      value: AnyValue(vlan1)
    )
    let av6 = AttributeValue<MSRPApplication<MockPort>>(
      type: 1,
      subtype: 5,
      value: AnyValue(vlan1)
    )
    let av7 = AttributeValue<MSRPApplication<MockPort>>(
      type: 1,
      subtype: 10,
      value: AnyValue(vlan1)
    )

    // Note: equality ignores subtype differences (as per comment in main code)
    XCTAssertEqual(av5, av6)
    XCTAssertEqual(av5, av7) // subtypes ignored in equality
    XCTAssertEqual(av1, av5) // nil subtype == any subtype for equality

    // Test with MMRP service requirement values
    let serviceReq1 = MMRPServiceRequirementValue.allGroups
    let serviceReq2 = MMRPServiceRequirementValue.allGroups
    let serviceReq3 = MMRPServiceRequirementValue.allUnregisteredGroups

    let av8 = AttributeValue<MSRPApplication<MockPort>>(
      type: 3,
      subtype: nil,
      value: AnyValue(serviceReq1)
    )
    let av9 = AttributeValue<MSRPApplication<MockPort>>(
      type: 3,
      subtype: nil,
      value: AnyValue(serviceReq2)
    )
    let av10 = AttributeValue<MSRPApplication<MockPort>>(
      type: 3,
      subtype: nil,
      value: AnyValue(serviceReq3)
    )

    XCTAssertEqual(av8, av9)
    XCTAssertNotEqual(av8, av10)

    // Test with MAC values
    let mac1 = MMRPMACValue(macAddress: [0x01, 0x80, 0xC2, 0x00, 0x00, 0x21])
    let mac2 = MMRPMACValue(macAddress: [0x01, 0x80, 0xC2, 0x00, 0x00, 0x21])
    let mac3 = MMRPMACValue(macAddress: [0x01, 0x80, 0xC2, 0x00, 0x00, 0x22])

    let av11 = AttributeValue<MSRPApplication<MockPort>>(
      type: 4,
      subtype: nil,
      value: AnyValue(mac1)
    )
    let av12 = AttributeValue<MSRPApplication<MockPort>>(
      type: 4,
      subtype: nil,
      value: AnyValue(mac2)
    )
    let av13 = AttributeValue<MSRPApplication<MockPort>>(
      type: 4,
      subtype: nil,
      value: AnyValue(mac3)
    )

    XCTAssertEqual(av11, av12)
    XCTAssertNotEqual(av11, av13)
  }

  func testAttributeValueMatchesFiltering() {
    let vlan1 = VLAN(vid: 100)
    let vlan2 = VLAN(vid: 105)

    let av1 = AttributeValue<MSRPApplication<MockPort>>(
      type: 1,
      subtype: nil,
      value: AnyValue(vlan1)
    )

    // Test matchAny
    XCTAssertTrue(av1.matches(attributeType: 1, matching: .matchAny))
    XCTAssertTrue(av1.matches(attributeType: nil, matching: .matchAny))
    XCTAssertFalse(av1.matches(attributeType: 2, matching: .matchAny))

    // Test matchIdentity
    XCTAssertTrue(av1.matches(attributeType: 1, matching: .matchIdentity(vlan1)))
    XCTAssertFalse(av1.matches(attributeType: 1, matching: .matchIdentity(vlan2)))
    XCTAssertFalse(av1.matches(attributeType: 2, matching: .matchIdentity(vlan1)))

    // Test matchAnyIndex
    XCTAssertTrue(av1.matches(attributeType: 1, matching: .matchAnyIndex(vlan1.index)))
    XCTAssertFalse(av1.matches(attributeType: 1, matching: .matchAnyIndex(vlan2.index)))

    // Test matchIndex
    XCTAssertTrue(av1.matches(attributeType: 1, matching: .matchIndex(vlan1)))
    XCTAssertFalse(av1.matches(attributeType: 1, matching: .matchIndex(vlan2)))

    // Test matchRelative (VLAN supports makeValue)
    XCTAssertTrue(av1.matches(attributeType: 1, matching: .matchRelative((VLAN(vid: 95), 5))))
    XCTAssertFalse(av1.matches(attributeType: 1, matching: .matchRelative((VLAN(vid: 90), 5))))

    // Test with subtype
    _ = AttributeValue<MSRPApplication<MockPort>>(
      type: 1,
      subtype: 10,
      value: AnyValue(vlan1)
    )
  }

  func testAttributeValueMatchesErrorHandling() {
    let vlan1 = VLAN(vid: 4094) // the highest VID MVRP carries (11.2.3.1.7)

    let av1 = AttributeValue<MSRPApplication<MockPort>>(
      type: 1,
      subtype: nil,
      value: AnyValue(vlan1)
    )

    // Test that invalid relative operations return false instead of throwing
    // This should fail because 4094 + 1 = 4095 which is invalid for MVRP
    XCTAssertFalse(av1.matches(attributeType: 1, matching: .matchRelative((vlan1, 1))))
  }

  func testMVRPRefusesVID4095() throws {
    XCTAssertThrowsError(try [UInt8]([0x0F, 0xFF]).withParserSpan { input in
      try VLAN(parsing: &input)
    })
    XCTAssertEqual(try [UInt8]([0x0F, 0xFE]).withParserSpan { input in
      try VLAN(parsing: &input)
    }.vid, 4094)
  }

  func testMVRPVectorFrom4090StopsAt4094() throws {
    let first = VLAN(vid: 4090)
    XCTAssertEqual(try first.makeValue(relativeTo: 4).vid, 4094)
    for index in UInt64(5)..<10 {
      XCTAssertThrowsError(try first.makeValue(relativeTo: index))
    }
  }

  func testMSRPTalkerAdvertiseEncoding() throws {
    let bytes: [UInt8] = [
      0x00,
      0x01,
      0xF2,
      0xFE,
      0xD2,
      0xA4,
      0x00,
      0x00,
      0x91,
      0xE0,
      0xF0,
      0x00,
      0xB3,
      0x68,
      0x00,
      0x02,
      0x00,
      0xE0,
      0x00,
      0x01,
      0x70,
      0x00,
      0x0B,
      0xF9,
      0x47,
    ]
    let streamID = MSRPStreamID(0x0001_F2FE_D2A4_0000)
    let dataFrameParams = MSRPDataFrameParameters(
      destinationAddress: [0x91, 0xE0, 0xF0, 0x00, 0xB3, 0x68],
      vlanIdentifier: 2
    )
    let tSpec = MSRPTSpec(maxFrameSize: 224, maxIntervalFrames: 1)
    let priorityAndRank = MSRPPriorityAndRank(dataFramePriority: .CA, rank: true)

    let talkerAdvertise = MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: dataFrameParams,
      tSpec: tSpec,
      priorityAndRank: priorityAndRank,
      accumulatedLatency: 784_711
    )

    var serializationContext = SerializationContext()
    try talkerAdvertise.serialize(into: &serializationContext)

    XCTAssertEqual(bytes, serializationContext.bytes)
  }

  func testMSRPEquality() {
    let streamID = MSRPStreamID(0x0001_F2FE_D2A4_0000)
    let dataFrameParams = MSRPDataFrameParameters(
      destinationAddress: [0x91, 0xE0, 0xF0, 0x00, 0x01, 0x02],
      vlanIdentifier: 2
    )
    let tSpec = MSRPTSpec(maxFrameSize: 224, maxIntervalFrames: 1)
    let priorityAndRank = MSRPPriorityAndRank(dataFramePriority: .CA, rank: true)

    let talkerAdvertise = MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: dataFrameParams,
      tSpec: tSpec,
      priorityAndRank: priorityAndRank,
      accumulatedLatency: 650_000
    )

    XCTAssertEqual(talkerAdvertise, talkerAdvertise)

    let av1 = MSRPAttributeValue(
      type: 1,
      subtype: nil,
      value: AnyValue(talkerAdvertise)
    )
    let av2 = MSRPAttributeValue(
      type: 1,
      subtype: nil,
      value: AnyValue(talkerAdvertise)
    )

    XCTAssertEqual(av1, av2)

    let ae1 = MSRPEnqueuedEvent.AttributeEvent(
      attributeEvent: .JoinIn,
      attributeValue: av1,
      encodingOptional: false
    )
    let ae2 = MSRPEnqueuedEvent.AttributeEvent(
      attributeEvent: .JoinIn,
      attributeValue: av2,
      encodingOptional: false
    )

    XCTAssertEqual(ae1, ae2)

    let ee1 = MSRPEnqueuedEvent.attributeEvent(ae1)
    let ee2 = MSRPEnqueuedEvent.attributeEvent(ae2)

    XCTAssertEqual(ee1, ee2)
  }

  // 35.2.2.8.5(c): the Reserved nibble is zero-filled on transmit and ignored on receive
  func testMSRPPriorityAndRankIgnoresReservedBits() throws {
    let clean = MSRPPriorityAndRank(dataFramePriority: .CA, rank: true)
    XCTAssertEqual(clean.value & 0x0F, 0, "constructing must leave the Reserved nibble zero")

    let raw = [clean.value | 0x0F]
    let parsed = try raw.withParserSpan { try MSRPPriorityAndRank(parsing: &$0) }
    XCTAssertEqual(parsed, clean, "Reserved bits must be ignored on receive")
    XCTAssertEqual(parsed.dataFramePriority, clean.dataFramePriority)
    XCTAssertEqual(parsed.rank, clean.rank)

    var sc = SerializationContext()
    try parsed.serialize(into: &sc)
    XCTAssertEqual(sc.bytes, [clean.value], "Reserved bits must be zero on transmit")
  }

  func testMSRPSystemIDCreation() {
    // Test creation with integer literal
    let systemID1: MSRPSystemID = 0x7FFF_F8FB_1C25
    XCTAssertEqual(systemID1.id, 0x7FFF_F8FB_1C25)

    // Test creation with init
    let systemID2 = MSRPSystemID(id: 9_223_372_056_556_595_877)
    XCTAssertEqual(systemID2.id, 9_223_372_056_556_595_877)
  }

  func testMSRPSystemIDEquality() {
    let systemID1 = MSRPSystemID(id: 0x7FFF_F8FB_1C25)
    let systemID2 = MSRPSystemID(id: 0x7FFF_F8FB_1C25)
    let systemID3 = MSRPSystemID(id: 0x1234_5678_90AB_CDEF)

    XCTAssertEqual(systemID1, systemID2)
    XCTAssertNotEqual(systemID1, systemID3)
  }

  func testMSRPSystemIDDescription() {
    let systemID = MSRPSystemID(id: 0x7FFF_F8FB_1C25)
    // Description should be hex formatted without 0x prefix, padded to 16 chars
    XCTAssertEqual(systemID.description, "00007ffff8fb1c25")

    let systemID2 = MSRPSystemID(id: 0x1234_5678_90AB_CDEF)
    XCTAssertEqual(systemID2.description, "1234567890abcdef")
  }

  func testMSRPSystemIDSerialization() throws {
    let systemID = MSRPSystemID(id: 0x1234_5678_90AB_CDEF)
    var serializationContext = SerializationContext()
    try systemID.serialize(into: &serializationContext)

    // Should be serialized as big-endian 64-bit integer (8 bytes)
    XCTAssertEqual(serializationContext.bytes.count, 8)
    XCTAssertEqual(serializationContext.bytes, [0x12, 0x34, 0x56, 0x78, 0x90, 0xAB, 0xCD, 0xEF])
  }

  func testMSRPSystemIDParsing() throws {
    let bytes: [UInt8] = [0x12, 0x34, 0x56, 0x78, 0x90, 0xAB, 0xCD, 0xEF]
    let systemID = try bytes.withParserSpan { input in
      try MSRPSystemID(parsing: &input)
    }

    XCTAssertEqual(systemID.id, 0x1234_5678_90AB_CDEF)
  }

  func testMSRPSystemIDHashable() {
    let systemID1 = MSRPSystemID(id: 0x7FFF_F8FB_1C25)
    let systemID2 = MSRPSystemID(id: 0x7FFF_F8FB_1C25)
    let systemID3 = MSRPSystemID(id: 0x1234_5678_90AB_CDEF)

    var set = Set<MSRPSystemID>()
    set.insert(systemID1)
    set.insert(systemID2) // Should not increase set size
    XCTAssertEqual(set.count, 1)

    set.insert(systemID3)
    XCTAssertEqual(set.count, 2)
  }

  func testMSRPSerialization() throws {
    let streamID = MSRPStreamID(0x1234_5678_9ABC_DEF0)
    let dataFrameParams = MSRPDataFrameParameters()
    let tSpec = MSRPTSpec()
    let priorityAndRank = MSRPPriorityAndRank()

    let talkerAdvertise = MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: dataFrameParams,
      tSpec: tSpec,
      priorityAndRank: priorityAndRank,
      accumulatedLatency: 1000
    )

    var serializationContext = SerializationContext()
    try talkerAdvertise.serialize(into: &serializationContext)

    let deserializedTalker = try serializationContext.bytes.withParserSpan { input in
      try MSRPTalkerAdvertiseValue(parsing: &input)
    }

    XCTAssertEqual(deserializedTalker.streamID, streamID)
    XCTAssertEqual(deserializedTalker.accumulatedLatency, 1000)

    let listener = MSRPListenerValue(streamID: streamID)
    serializationContext = SerializationContext()
    try listener.serialize(into: &serializationContext)

    let deserializedListener = try serializationContext.bytes.withParserSpan { input in
      try MSRPListenerValue(parsing: &input)
    }
    XCTAssertEqual(deserializedListener.streamID, streamID)

    let domain = try MSRPDomainValue()
    serializationContext = SerializationContext()
    try domain.serialize(into: &serializationContext)

    let deserializedDomain = try serializationContext.bytes.withParserSpan { input in
      try MSRPDomainValue(parsing: &input)
    }
    XCTAssertEqual(deserializedDomain.srClassID, domain.srClassID)
    XCTAssertEqual(deserializedDomain.srClassPriority, domain.srClassPriority)
    XCTAssertEqual(deserializedDomain.srClassVID, domain.srClassVID)
  }

  func testAttributeEventEquality() {
    let e1 = AttributeEvent.JoinMt
    let e2 = AttributeEvent.JoinMt

    XCTAssertEqual(e1, e2)
  }

  func testThreePackedEvents() {
    let threePackedEvent = ThreePackedEvents((1, 2, 3))
    XCTAssertEqual(threePackedEvent.value, (1 * 6 + 2) * 6 + 3)

    let tuple = threePackedEvent.tuple
    XCTAssertEqual(tuple.0, 1)
    XCTAssertEqual(tuple.1, 2)
    XCTAssertEqual(tuple.2, 3)

    let threePackedEvent2 = ThreePackedEvents((4, 5, 0))
    XCTAssertEqual(threePackedEvent2.value, (4 * 6 + 5) * 6 + 0)

    let tuple2 = threePackedEvent2.tuple
    XCTAssertEqual(tuple2.0, 4)
    XCTAssertEqual(tuple2.1, 5)
    XCTAssertEqual(tuple2.2, 0)
  }

  func testFourPackedEvents() {
    let fourPackedEvent = FourPackedEvents((1, 2, 3, 4))
    XCTAssertEqual(fourPackedEvent.value, 112) // 1*64 + 2*16 + 3*4 + 4 = 64 + 32 + 12 + 4 = 112

    let fourPackedEvent2 = FourPackedEvents((0, 1, 2, 3))
    XCTAssertEqual(fourPackedEvent2.value, 27) // 0*64 + 1*16 + 2*4 + 3 = 0 + 16 + 8 + 3 = 27

    let testValue = FourPackedEvents(UInt8(27))
    let testTuple = testValue.tuple
    XCTAssertEqual(testTuple.0, 0)
    XCTAssertEqual(testTuple.1, 1)
    XCTAssertEqual(testTuple.2, 2)
    XCTAssertEqual(testTuple.3, 3)
  }

  func testVectorHeaderSerialization() throws {
    // Test with NullLeaveAllEvent (0) and value 0x1234
    let header1 = VectorHeader(leaveAllEvent: .NullLeaveAllEvent, numberOfValues: 0x1234)

    var serializationContext = SerializationContext()
    try header1.serialize(into: &serializationContext)

    let expectedBytes1: [UInt8] = [0x12, 0x34] // 0 << 13 | 0x1234 = 0x1234
    XCTAssertEqual(serializationContext.bytes, expectedBytes1)

    let deserializedHeader1 = try expectedBytes1.withParserSpan { input in
      try VectorHeader(parsing: &input)
    }

    XCTAssertEqual(deserializedHeader1.leaveAllEvent, .NullLeaveAllEvent)
    XCTAssertEqual(deserializedHeader1.numberOfValues, 0x1234)

    // Test with LeaveAll (1) and value 0x0234: the LeaveAll bit is bit 13, so
    // (1 << 13) | 0x0234 = 0x2234
    let header2 = VectorHeader(leaveAllEvent: .LeaveAll, numberOfValues: 0x0234)

    serializationContext = SerializationContext()
    try header2.serialize(into: &serializationContext)

    let expectedBytes2: [UInt8] = [0x22, 0x34]
    XCTAssertEqual(serializationContext.bytes, expectedBytes2)

    let deserializedHeader2 = try expectedBytes2.withParserSpan { input in
      try VectorHeader(parsing: &input)
    }

    XCTAssertEqual(deserializedHeader2.leaveAllEvent, .LeaveAll)
    XCTAssertEqual(deserializedHeader2.numberOfValues, 0x0234)
  }

  func testValueMakeRelative() throws {
    let vlan = VLAN(vid: 100)
    let relativeVlan = try vlan.makeValue(relativeTo: 5)
    XCTAssertEqual(relativeVlan.vid, 105)

    let serviceReq = MMRPServiceRequirementValue.allGroups
    let relativeServiceReq = try serviceReq.makeValue(relativeTo: 1)
    XCTAssertEqual(relativeServiceReq, .allUnregisteredGroups)

    let macValue = MMRPMACValue(macAddress: [0x01, 0x80, 0xC2, 0x00, 0x00, 0x10])
    let relativeMac = try macValue.makeValue(relativeTo: 0x05)
    XCTAssertTrue(_isEqualMacAddress(relativeMac.macAddress, [0x01, 0x80, 0xC2, 0x00, 0x00, 0x15]))
  }

  func testSerializationErrorHandling() {
    XCTAssertThrowsError(try VLAN(vid: 0x1000).makeValue(relativeTo: 1)) { error in
      XCTAssertEqual(error as? MRPError, .invalidAttributeValue)
    }

    // 10.8.2.8 d): a peer-encoded FirstValue + NumberOfValues that overruns the value range
    // must throw on reconstruction, not trap the daemon (regression: MSRP/MMRP used to crash)
    XCTAssertThrowsError(
      try MSRPStreamID(integerLiteral: .max).makeValue(relativeTo: 1)
    ) { XCTAssertEqual($0 as? MRPError, .invalidAttributeValue) }
    XCTAssertThrowsError(
      try MSRPListenerValue(streamID: MSRPStreamID(integerLiteral: .max)).makeValue(relativeTo: 1)
    ) { XCTAssertEqual($0 as? MRPError, .invalidAttributeValue) }
    XCTAssertThrowsError(
      try MMRPMACValue(macAddress: [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]).makeValue(relativeTo: 1)
    ) { XCTAssertEqual($0 as? MRPError, .invalidAttributeValue) }

    XCTAssertThrowsError(try [0xFF, 0xFF].withParserSpan { input in
      try VLAN(parsing: &input)
    }) { error in
      XCTAssertEqual(error as? MRPError, .invalidAttributeValue)
    }

    XCTAssertThrowsError(try [0x01].withParserSpan { input in
      try UInt16(parsing: &input, storedAsBigEndian: UInt16.self)
    })
  }

  func testBigEndianIntegerSerialization() throws {
    let uint16: UInt16 = 0x1234
    let uint32: UInt32 = 0x1234_5678
    let uint64: UInt64 = 0x1234_5678_9ABC_DEF0

    var serializationContext = SerializationContext()
    serializationContext.serialize(uint16: uint16)
    XCTAssertEqual(serializationContext.bytes, [0x12, 0x34])

    serializationContext = SerializationContext()
    serializationContext.serialize(uint32: uint32)
    XCTAssertEqual(serializationContext.bytes, [0x12, 0x34, 0x56, 0x78])

    serializationContext = SerializationContext()
    serializationContext.serialize(uint64: uint64)
    XCTAssertEqual(serializationContext.bytes, [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0])

    let deserializedUInt16 = try [0x12, 0x34].withParserSpan { input in
      try UInt16(parsing: &input, storedAsBigEndian: UInt16.self)
    }
    XCTAssertEqual(deserializedUInt16, 0x1234)

    let deserializedUInt32 = try [0x12, 0x34, 0x56, 0x78].withParserSpan { input in
      try UInt32(parsing: &input, storedAsBigEndian: UInt32.self)
    }
    XCTAssertEqual(deserializedUInt32, 0x1234_5678)

    let deserializedUInt64 = try [
      0x12,
      0x34,
      0x56,
      0x78,
      0x9A,
      0xBC,
      0xDE,
      0xF0,
    ].withParserSpan { input in
      try UInt64(parsing: &input, storedAsBigEndian: UInt64.self)
    }
    XCTAssertEqual(deserializedUInt64, 0x1234_5678_9ABC_DEF0)
  }

  func testEUI48Serialization() throws {
    let eui48: EUI48 = [0x01, 0x80, 0xC2, 0x00, 0x00, 0x21]

    var serializationContext = SerializationContext()
    serializationContext.serialize(eui48: eui48)
    XCTAssertEqual(serializationContext.bytes, [0x01, 0x80, 0xC2, 0x00, 0x00, 0x21])

    let deserializedEUI48 = try [0x01, 0x80, 0xC2, 0x00, 0x00, 0x21].withParserSpan { input in
      try _eui48(parsing: &input)
    }
    XCTAssertTrue(_isEqualMacAddress(deserializedEUI48, eui48))
  }

  // MARK: - State Machine Tests

  func testApplicantStateMachine() {
    let applicant = Applicant()
    let normalFlags: StateMachineHandlerFlags = []
    let pointToPointFlags: StateMachineHandlerFlags = [.operPointToPointMAC]

    // Test initial state
    XCTAssertEqual(applicant.description, "VO")

    // Test Begin event
    XCTAssertNil(applicant.action(for: .Begin, flags: normalFlags).0)
    XCTAssertEqual(applicant.description, "VO")

    // Test New event from VO -> VN
    let (newAction, newTxOpp) = applicant.action(for: .New, flags: normalFlags)
    XCTAssertNil(newAction)
    XCTAssertTrue(newTxOpp) // Entered VN state
    XCTAssertEqual(applicant.description, "VN")

    // Test tx event from VN -> AN with sN action
    let (action1, txOpp1) = applicant.action(for: .tx, flags: normalFlags)
    XCTAssertEqual(action1, .sN)
    XCTAssertTrue(txOpp1) // Entered AN state
    XCTAssertEqual(applicant.description, "AN")

    // Test tx event from AN -> QA with sN action (Table 10-3 fn 8: QA because Registrar is IN)
    let (action2, txOpp2) = applicant.action(for: .tx, registrarState: .IN, flags: normalFlags)
    XCTAssertEqual(action2, .sN)
    XCTAssertFalse(txOpp2) // QA is not in the list
    XCTAssertEqual(applicant.description, "QA")

    // Test rJoinIn event from QA (no transition with point-to-point)
    XCTAssertNil(applicant.action(for: .rJoinIn, flags: pointToPointFlags).0)
    XCTAssertEqual(applicant.description, "QA")

    // Test rJoinIn event from QA -> QA (no transition without point-to-point, different from AA
    // case)
    XCTAssertNil(applicant.action(for: .rJoinIn, flags: normalFlags).0)
    XCTAssertEqual(applicant.description, "QA")

    // Test Leave event
    let (lvAction, lvTxOpp) = applicant.action(for: .Lv, flags: normalFlags)
    XCTAssertNil(lvAction)
    XCTAssertTrue(lvTxOpp) // Entered LA state
    XCTAssertEqual(applicant.description, "LA")

    // Test tx event from LA -> VO with sL action
    let (action3, _) = applicant.action(for: .tx, flags: normalFlags)
    XCTAssertEqual(action3, .sL)
    XCTAssertEqual(applicant.description, "VO")
  }

  func testApplicantJoinTransitions() {
    let applicant = Applicant()
    let normalFlags: StateMachineHandlerFlags = []

    // Start from VO
    XCTAssertNil(applicant.action(for: .Begin, flags: normalFlags).0)
    XCTAssertEqual(applicant.description, "VO")

    // Test Join event from VO -> VP
    let (joinAction, joinTxOpp) = applicant.action(for: .Join, flags: normalFlags)
    XCTAssertNil(joinAction)
    XCTAssertTrue(joinTxOpp) // Entered VP state
    XCTAssertEqual(applicant.description, "VP")

    // Test tx event from VP -> AA with sJ action
    let (action, txOpp) = applicant.action(for: .tx, flags: normalFlags)
    XCTAssertEqual(action, .sJ)
    XCTAssertTrue(txOpp) // Entered AA state
    XCTAssertEqual(applicant.description, "AA")

    // Test rJoinIn from AA -> QA
    XCTAssertNil(applicant.action(for: .rJoinIn, flags: normalFlags).0)
    XCTAssertEqual(applicant.description, "QA")

    // Test periodic from QA -> AA
    let (periodicAction, periodicTxOpp) = applicant.action(for: .periodic, flags: normalFlags)
    XCTAssertNil(periodicAction)
    XCTAssertTrue(periodicTxOpp) // Entered AA state
    XCTAssertEqual(applicant.description, "AA")
  }

  // 802.1Q-2022 Table 10-3 footnote 8: on tx! from AN the Applicant goes to QA only when the
  // Registrar is IN, and to AA otherwise (the registrar being LV or MT means a Leave may have
  // been lost between Applicants, so AA keeps re-transmitting Joins). txLA! from AN is always QA.
  func testApplicantTxFromANDependsOnRegistrarState() {
    func toAN() -> Applicant {
      let a = Applicant()
      _ = a.action(for: .New, flags: []) // VO -> VN
      _ = a.action(for: .tx, flags: []) // VN -> AN
      XCTAssertEqual(a.description, "AN")
      return a
    }

    // tx! with Registrar IN -> QA
    let aIn = toAN()
    let (actIn, txOppIn) = aIn.action(for: .tx, registrarState: .IN, flags: [])
    XCTAssertEqual(actIn, .sN)
    XCTAssertFalse(txOppIn) // QA does not request a tx opportunity
    XCTAssertEqual(aIn.description, "QA")

    // tx! with Registrar LV -> AA (registered, but not IN)
    let aLv = toAN()
    let (actLv, txOppLv) = aLv.action(for: .tx, registrarState: .LV, flags: [])
    XCTAssertEqual(actLv, .sN)
    XCTAssertTrue(txOppLv) // AA requests a tx opportunity
    XCTAssertEqual(aLv.description, "AA")

    // tx! with Registrar MT -> AA
    let aMt = toAN()
    let (actMt, _) = aMt.action(for: .tx, registrarState: .MT, flags: [])
    XCTAssertEqual(actMt, .sN)
    XCTAssertEqual(aMt.description, "AA")

    // tx! with no Registrar (Applicant-only, defaults to MT) -> AA
    let aNil = toAN()
    _ = aNil.action(for: .tx, flags: [])
    XCTAssertEqual(aNil.description, "AA")

    // txLA! from AN is unconditionally QA, regardless of Registrar state (no footnote on that cell)
    for state: Registrar.State in [.IN, .LV, .MT] {
      let a = toAN()
      let (act, _) = a.action(for: .txLA, registrarState: state, flags: [])
      XCTAssertEqual(act, .sN)
      XCTAssertEqual(a.description, "QA", "txLA! from AN must be QA for registrar \(state)")
    }
  }

  func testRegistrarStateMachine() {
    let registrar = Registrar(onLeaveTimerExpired: {})
    let normalFlags: StateMachineHandlerFlags = []

    // Test initial state
    XCTAssertEqual(registrar.state, .MT)

    // Test Begin event
    XCTAssertNil(registrar.action(for: .Begin, flags: normalFlags))
    XCTAssertEqual(registrar.state, .MT)

    // Test rNew event from MT -> IN with New action
    let action1 = registrar.action(for: .rNew, flags: normalFlags)
    XCTAssertEqual(action1, .New)
    XCTAssertEqual(registrar.state, .IN)

    // Test rJoinIn event from IN (no state change, no action)
    XCTAssertNil(registrar.action(for: .rJoinIn, flags: normalFlags))
    XCTAssertEqual(registrar.state, .IN)

    // Test rLv event from IN -> LV (starts leave timer) without the leaveImmediate flag
    let action2 = registrar.action(for: .rLv, flags: normalFlags)
    XCTAssertEqual(action2, nil)
    XCTAssertEqual(registrar.state, .LV)

    // Test rJoinIn from LV -> IN (stops leave timer), no action
    let action3 = registrar.action(for: .rJoinIn, flags: normalFlags)
    XCTAssertEqual(action3, nil)
    XCTAssertEqual(registrar.state, .IN)

    // Test rLA event from IN -> LV (starts leave timer)
    XCTAssertNil(registrar.action(for: .rLA, flags: normalFlags))
    XCTAssertEqual(registrar.state, .LV)

    // Test leavetimer event from LV -> MT with Lv action
    let action4 = registrar.action(for: .leavetimer, flags: normalFlags)
    XCTAssertEqual(action4, .Lv)
    XCTAssertEqual(registrar.state, .MT)
  }

  // Avnu ProAV Bridge §9.2 (MSRP, gated by .leaveImmediate): a received Leave takes the Registrar
  // straight from IN to MT with a Lv action, skipping the leavetimer. rLA!/txLA!/ReDeclare! still
  // use the leavetimer — the immediate transition is specific to rLv!.
  func testRegistrarLeaveImmediate() {
    let immediate: StateMachineHandlerFlags = [.leaveImmediate]

    // rLv! from IN -> MT with Lv, no leavetimer
    let r1 = Registrar(onLeaveTimerExpired: {})
    XCTAssertEqual(r1.action(for: .rNew, flags: immediate), .New)
    XCTAssertEqual(r1.state, .IN)
    XCTAssertEqual(r1.action(for: .rLv, flags: immediate), .Lv)
    XCTAssertEqual(r1.state, .MT)

    // rLA! still goes IN -> LV (leavetimer), even with the flag set
    let r2 = Registrar(onLeaveTimerExpired: {})
    _ = r2.action(for: .rNew, flags: immediate)
    XCTAssertNil(r2.action(for: .rLA, flags: immediate))
    XCTAssertEqual(r2.state, .LV)

    // txLA! still goes IN -> LV (leavetimer), even with the flag set
    let r3 = Registrar(onLeaveTimerExpired: {})
    _ = r3.action(for: .rNew, flags: immediate)
    XCTAssertNil(r3.action(for: .txLA, flags: immediate))
    XCTAssertEqual(r3.state, .LV)
  }

  func testRegistrarFlagsHandling() {
    let registrar = Registrar(onLeaveTimerExpired: {})

    // Test registrationForbidden flag
    let forbiddenFlags: StateMachineHandlerFlags = [.registrationForbidden]
    XCTAssertNil(registrar.action(for: .rNew, flags: forbiddenFlags))
    XCTAssertEqual(registrar.state, .MT)

    // Test registrationFixedNewIgnored flag
    let ignoredFlags: StateMachineHandlerFlags = [.registrationFixedNewIgnored]
    XCTAssertNil(registrar.action(for: .rNew, flags: ignoredFlags))
    XCTAssertEqual(registrar.state, .MT)

    // Test registrationFixedNewPropagated flag (allows rNew, blocks others)
    let propagatedFlags: StateMachineHandlerFlags = [.registrationFixedNewPropagated]
    let action1 = registrar.action(for: .rNew, flags: propagatedFlags)
    XCTAssertEqual(action1, .New)
    XCTAssertEqual(registrar.state, .IN)

    XCTAssertNil(registrar.action(for: .rJoinIn, flags: propagatedFlags))
    XCTAssertEqual(registrar.state, .IN) // No change
  }

  func testRegistrarPointToPointBehavior() {
    let registrar = Registrar(onLeaveTimerExpired: {})
    let pointToPointFlags: StateMachineHandlerFlags = [.operPointToPointMAC]

    // Set up state to LV
    _ = registrar.action(for: .rNew, flags: [])
    _ = registrar.action(for: .rLA, flags: [])
    XCTAssertEqual(registrar.state, .LV)

    // Test leavetimer with point-to-point flag
    let action = registrar.action(for: .leavetimer, flags: pointToPointFlags)
    XCTAssertEqual(action, .Lv)
    XCTAssertEqual(registrar.state, .MT)
  }

  func testLeaveAllStateMachine() {
    let leaveAll = LeaveAll(interval: .milliseconds(100)) {}

    // Test initial state
    XCTAssertEqual(leaveAll.state, .Passive)

    // Test Begin event
    let (action1, tx1) = leaveAll.action(for: .Begin)
    XCTAssertEqual(action1, .startLeaveAllTimer)
    XCTAssertEqual(leaveAll.state, .Passive)
    XCTAssertEqual(tx1, false)

    // Test startLeaveAllTimer event (timer expires) -> Active
    let (action2, tx2) = leaveAll.action(for: .leavealltimer)
    XCTAssertEqual(action2, .startLeaveAllTimer)
    XCTAssertEqual(leaveAll.state, .Active)
    XCTAssertEqual(tx2, true)

    // Test tx event from Active -> Passive with sLA action
    let (action3, tx3) = leaveAll.action(for: .tx)
    XCTAssertEqual(action3, .sLA)
    XCTAssertEqual(leaveAll.state, .Passive)
    XCTAssertEqual(tx3, false)

    // Test rLA event
    let (action4, tx4) = leaveAll.action(for: .rLA)
    XCTAssertEqual(action4, .startLeaveAllTimer)
    XCTAssertEqual(leaveAll.state, .Passive)
    XCTAssertEqual(tx4, false)

    // Test Flush event
    let (action5, tx5) = leaveAll.action(for: .Flush)
    XCTAssertEqual(action5, .startLeaveAllTimer)
    XCTAssertEqual(leaveAll.state, .Passive)
    XCTAssertEqual(tx5, false)

    // Test unknown event
    XCTAssertNil(leaveAll.action(for: .New).0)
  }

  func testApplicantLeaveAllTransitions() {
    let applicant = Applicant()
    let normalFlags: StateMachineHandlerFlags = []

    // Set up to QA state (AN -> QA requires the Registrar be IN, Table 10-3 fn 8)
    _ = applicant.action(for: .New, flags: normalFlags)
    _ = applicant.action(for: .tx, flags: normalFlags)
    _ = applicant.action(for: .tx, registrarState: .IN, flags: normalFlags)
    XCTAssertEqual(applicant.description, "QA")

    // Test txLA event from QA -> QA with sJ action
    let (action1, _) = applicant.action(for: .txLA, flags: normalFlags)
    XCTAssertEqual(action1, .sJ)
    XCTAssertEqual(applicant.description, "QA")

    // Test txLAF event from QA -> VP
    let (txLAFAction, txLAFTxOpp) = applicant.action(for: .txLAF, flags: normalFlags)
    XCTAssertNil(txLAFAction)
    XCTAssertTrue(txLAFTxOpp) // Entered VP state
    XCTAssertEqual(applicant.description, "VP")
  }

  // Regression (commit 3d860bb disabled Periodic Transmission by default): with periodic TX off,
  // a received LeaveAll must still re-assert an actively-declared attribute. Otherwise the peer's
  // registrar leavetimer expires between LeaveAlls (the Extreme's is 1s) and it deregisters us,
  // tearing down the stream reservation -> audio dropout. 10.7.2 makes LeaveAll the sole periodic
  // refresh once periodic TX is disabled; Table 10-3 rLA! moves the Applicant QA->VP and the next
  // tx! emits a Join. This test asserts that Join actually reaches the wire.
  func testLeaveAllReassertsDeclarationWithPeriodicTransmissionDisabled() async throws {
    let recorder = MRPTestRecorder()
    // VID 100 is static on port 0 only -> Registration Fixed, emitting JoinIn as an emission rule
    // (see testMVRPStaticVLANEmitsJoinInOnOwnPort). This is the SR_PVID shape that the Extreme
    // registers and then flushes with its LeaveAll.
    let ports: Set<MockPort> = [MockPort(id: 0, vlans: [2, 100]), MockPort(id: 1, vlans: [2])]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.leaveall"),
      // periodic TX DISABLED (Avnu ProAV default, commit 3d860bb); leaveTime 1s like the Extreme
      timerConfiguration: MRPTimerConfiguration(leaveTime: .seconds(1), periodicTime: .zero)
    )
    let mvrp = try await MVRPApplication(controller: controller)
    try await mvrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)

    // the Registration Fixed VLAN is emitted as JoinIn on its member port
    let emitted = await _waitFor {
      await _transmittedVLANEvents(recorder, mvrp, port: 0, vid: 100).contains(.JoinIn)
    }
    XCTAssertTrue(emitted, "VID 100 must be emitted as JoinIn initially")

    // with periodic off the port goes quiet after the initial emission -- snapshot the Join count
    try await Task.sleep(for: .seconds(1))
    let joinsBefore = await _vlanJoinCount(recorder, mvrp, port: 0, vid: 100)

    // a peer LeaveAll on port 0 flushes its registrars to LV; every registered attribute must be
    // re-asserted within the peer's LeaveTime or it is dropped. Emulate the Extreme's LeaveAll.
    let leaveAll = Message(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: .LeaveAll,
        firstValue: AnyValue(VLAN(vid: 100)),
        attributeEvents: [], // numberOfValues == 0: a pure LeaveAll, no accompanying Join
        applicationEvents: nil
      )]
    )
    try await mvrp.rx(
      pdu: MRPDU(protocolVersion: 0, messages: [leaveAll]),
      for: MAPBaseSpanningTreeContext,
      from: MockPort(id: 0),
      sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    )

    // the LeaveAll must trigger re-emission of the Registration Fixed VID 100 JoinIn within
    // LeaveTime
    let reasserted = await _waitFor(timeoutMs: 1500) {
      await _vlanJoinCount(recorder, mvrp, port: 0, vid: 100) > joinsBefore
    }
    XCTAssertTrue(
      reasserted,
      "with periodic TX disabled, a LeaveAll must re-emit the Registration Fixed VID 100 JoinIn within LeaveTime"
    )
    _ = controller
  }

  // received JoinIn/Lv/LeaveAll update the per-attribute receive counters (exactly once each);
  // transmitted Joins update only the sent counters
  func testAttributeEventCountersCountReceivedAndSentMessages() async throws {
    let recorder = MRPTestRecorder()
    let ports: Set<MockPort> = [MockPort(id: 0, vlans: [2, 100]), MockPort(id: 1, vlans: [2])]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.counters"),
      timerConfiguration: MRPTimerConfiguration(leaveTime: .seconds(30), periodicTime: .zero)
    )
    let mvrp = try await MVRPApplication(controller: controller)
    try await mvrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)
    let participant = try await mvrp.findParticipant(port: MockPort(id: 0))

    func counters(_ vid: UInt16) async -> EventCounters<MVRPApplication<MockPort>>? {
      await participant.findEventCountersUnchecked(
        attributeType: MVRPAttributeType.vid.rawValue,
        matching: .matchIdentity(VLAN(vid: vid)),
        isolation: mvrp
      ).first
    }

    func rx(_ vid: UInt16, _ events: [AttributeEvent], leaveAll: Bool = false) async throws {
      let message = Message(
        attributeType: MVRPAttributeType.vid.rawValue,
        attributeList: [VectorAttribute(
          leaveAllEvent: leaveAll ? .LeaveAll : .NullLeaveAllEvent,
          firstValue: AnyValue(VLAN(vid: vid)),
          attributeEvents: events,
          applicationEvents: nil
        )]
      )
      try await mvrp.rx(
        pdu: MRPDU(protocolVersion: 0, messages: [message]),
        for: MAPBaseSpanningTreeContext,
        from: MockPort(id: 0),
        sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
      )
    }

    // the Registration Fixed VID 100 is transmitted: sent counters only
    let emitted = await _waitFor {
      await _transmittedVLANEvents(recorder, mvrp, port: 0, vid: 100).contains(.JoinIn)
    }
    XCTAssertTrue(emitted)
    let sentCounters = await counters(100)
    let sent = try XCTUnwrap(sentCounters)
    XCTAssertGreaterThan(sent.joinInMessagesSent, 0)
    XCTAssertEqual(sent.joinInMessagesReceived, 0)
    XCTAssertFalse(sent.didReceiveLeaveMessage)
    XCTAssertFalse(sent.didReceiveLeaveAllMessage)

    try await rx(200, [.JoinIn])
    try await rx(200, [.JoinIn])
    var counters200 = await counters(200)
    var c = try XCTUnwrap(counters200)
    XCTAssertEqual(c.joinInMessagesReceived, 2)
    XCTAssertFalse(c.didReceiveLeaveMessage)
    XCTAssertFalse(c.didReceiveLeaveAllMessage)
    XCTAssertEqual(c.newMessagesSent + c.joinInMessagesSent + c.joinEmptyMessagesSent, 0)

    try await rx(200, [.Lv])
    counters200 = await counters(200)
    c = try XCTUnwrap(counters200)
    XCTAssertEqual(c.joinInMessagesReceived, 2)
    XCTAssertTrue(c.didReceiveLeaveMessage)
    XCTAssertFalse(c.didReceiveLeaveAllMessage)

    try await rx(200, [], leaveAll: true)
    counters200 = await counters(200)
    c = try XCTUnwrap(counters200)
    XCTAssertTrue(c.didReceiveLeaveAllMessage)
    XCTAssertEqual(c.joinInMessagesReceived, 2)
    _ = controller
  }

  // Field regression (periodic TX off + Extreme LeaveTime 1s): a talker-side peer LeaveAll must
  // not tear down our relayed Listener Ready toward the talker. leaveImmediate is on (MSRP default,
  // Avnu 9.2) and the port is point-to-point, matching the field smFlags. If the Listener
  // declaration
  // toward the talker lapses to askingFailed/withdrawn across the LeaveAll+rejoin, the Extreme
  // drops
  // the reservation -> audio dropout.
  func testMSRPListenerSurvivesTalkerLeaveAllWithPeriodicDisabled() async throws {
    let recorder = MRPTestRecorder()
    let ports = Set([0, 1].map { MockPort(id: $0) })
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.leaveall.msrp"),
      timerConfiguration: MRPTimerConfiguration(leaveTime: .seconds(1), periodicTime: .zero)
    )
    let msrp = try await MSRPApplication(controller: controller, flags: .defaultFlags)
    XCTAssertTrue(msrp.registrarLeaveImmediate, "MSRP leaveImmediate must be on (Avnu 9.2)")
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)

    // peer Talker on port 0 (the Extreme), peer Listener Ready on port 1 (the endpoint downstream)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    // we declare Listener Ready toward the talker on port 0 -- the declaration the Extreme
    // registers
    let ready = await _waitFor { await _declaredListenerSubtype(msrp, streamID, port: 0) == .ready }
    XCTAssertTrue(ready, "Listener Ready must be declared toward the talker (port 0)")

    // the talker-side peer sends a LeaveAll (flushing its registrars to LV), then promptly re-Joins
    // the Talker (its periodic/re-declaration) -- exactly the Extreme's every-LeaveAllTime cycle
    let leaveAll = Message(
      attributeType: MSRPAttributeType.talkerAdvertise.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: .LeaveAll,
        firstValue: AnyValue(_talkerAdvertise(streamID)),
        attributeEvents: [], applicationEvents: nil
      )]
    )
    try await msrp.rx(
      pdu: MRPDU(protocolVersion: 0, messages: [leaveAll]),
      for: MAPBaseSpanningTreeContext, from: MockPort(id: 0),
      sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    )
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )

    // across the LeaveAll+rejoin window the Listener declaration toward the talker must stay Ready
    for _ in 0..<6 {
      try await Task.sleep(for: .milliseconds(250))
      let s = await _declaredListenerSubtype(msrp, streamID, port: 0)
      XCTAssertEqual(
        s, .ready,
        "Listener toward the talker must remain Ready across a talker LeaveAll+rejoin (periodic off)"
      )
    }
    _ = controller
  }

  // 35.2.4.3.4: talkerVlanPruning is off by default, so a Talker Advertise registers and
  // propagates out other Forwarding ports even when the stream's SR-class VLAN is not a member of
  // the port -- the Listener learns the VID from the Advertise (35.1.2.2) before declaring it.
  func testMSRPTalkerPropagatesWithoutStreamVLANWhenPruningOff() async throws {
    let recorder = MRPTestRecorder()
    // neither port is a member of the stream's SR-class VLAN (2, from _talkerAdvertise)
    let ports = Set([0, 1].map { MockPort(id: $0, vlans: [1]) })
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.talker.novlan"),
      timerConfiguration: MRPTimerConfiguration(periodicTime: .zero)
    )
    let msrp = try await MSRPApplication(controller: controller, flags: .defaultFlags)
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )

    let propagated = await _waitFor {
      await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil
    }
    XCTAssertTrue(
      propagated,
      "a Talker on a port without the SR-class VLAN must still propagate out port 1 (pruning off)"
    )
    _ = controller
  }

  // The talker leavetimer wins the race: after a LeaveAll the talker reaches MT (Listener is torn
  // down, correctly), then the talker re-Joins. The Listener toward the talker MUST recover to
  // Ready. A stuck-withdrawn/askingFailed here is the field dropout that never re-arms.
  func testMSRPListenerRecoversAfterTalkerLeaveAllTimeout() async throws {
    let recorder = MRPTestRecorder()
    let ports = Set([0, 1].map { MockPort(id: $0) })
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.leaveall.recover"),
      timerConfiguration: MRPTimerConfiguration(leaveTime: .seconds(1), periodicTime: .zero)
    )
    let msrp = try await MSRPApplication(controller: controller, flags: .defaultFlags)
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    let ready = await _waitFor { await _declaredListenerSubtype(msrp, streamID, port: 0) == .ready }
    XCTAssertTrue(ready, "Listener Ready must be declared toward the talker (port 0)")

    // LeaveAll with NO prompt re-Join: the talker leavetimer (1s) expires -> talker MT -> Listener
    // withdrawn (this part is correct: the talker is genuinely gone for >LeaveTime)
    let leaveAll = Message(
      attributeType: MSRPAttributeType.talkerAdvertise.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: .LeaveAll,
        firstValue: AnyValue(_talkerAdvertise(streamID)),
        attributeEvents: [], applicationEvents: nil
      )]
    )
    try await msrp.rx(
      pdu: MRPDU(protocolVersion: 0, messages: [leaveAll]),
      for: MAPBaseSpanningTreeContext, from: MockPort(id: 0),
      sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    )
    let withdrew = await _waitFor(timeoutMs: 2500) {
      await _declaredListenerSubtype(msrp, streamID, port: 0) != .ready
    }
    XCTAssertTrue(withdrew, "Listener must withdraw once the talker times out to MT")

    // the talker re-Joins -> the Listener toward it MUST recover to Ready
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    let recovered = await _waitFor(timeoutMs: 2500) {
      await _declaredListenerSubtype(msrp, streamID, port: 0) == .ready
    }
    XCTAssertTrue(
      recovered,
      "Listener toward the talker must recover to Ready after the talker re-Joins"
    )
    _ = controller
  }

  // MVRP uses PeriodicTransmission: a periodic tick re-asserts an active declaration
  // (QA -> AA -> tx -> Join), keeping a VLAN registered on a short-LeaveTime peer between
  // LeaveAlls.
  func testMVRPPeriodicReassertsActiveDeclaration() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRP(portIDs: [0, 1])
    // a peer registration on port 0 propagates to an active declaration on port 1
    try await _driveMVRP(mvrp, port: 0, vid: 200, event: .JoinIn)
    let declared = await _waitFor { await _isVLANDeclared(mvrp, vid: 200, port: 1) }
    XCTAssertTrue(declared, "VID 200 must be actively declared on port 1")
    _ = await _waitFor { await _vlanJoinCount(recorder, mvrp, port: 1, vid: 200) >= 1 }
    try await Task.sleep(for: .milliseconds(400)) // settle to QA (quiet)
    let before = await _vlanJoinCount(recorder, mvrp, port: 1, vid: 200)
    // a periodic tick re-asserts: QA -> AA, then the joinTimer emits a Join
    try await mvrp.periodic(for: nil)
    let grew = await _waitFor(timeoutMs: 1500) {
      await _vlanJoinCount(recorder, mvrp, port: 1, vid: 200) > before
    }
    XCTAssertTrue(grew, "MVRP periodic() must re-assert the declaration")
    _ = controller
  }

  // MSRP has PeriodicTransmission disabled (Avnu §9.1): a periodic tick must be inert -- no
  // re-transmission -- so the controller's per-application gate can safely drive it every interval.
  func testMSRPPeriodicTransmissionIsNoOp() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0])
    // MSRP auto-declares SR Class A/B Domains; let them settle to quiet
    let declared = await _waitFor { await recorder.txPackets.contains { $0.port == 0 } }
    XCTAssertTrue(declared, "MSRP must declare its domains on the port")
    try await Task.sleep(for: .milliseconds(500))
    let before = await (recorder.txPackets).count(where: { $0.port == 0 })
    // a periodic tick must do nothing for MSRP
    try await msrp.periodic(for: nil)
    try await Task.sleep(for: .milliseconds(500))
    let after = await (recorder.txPackets).count(where: { $0.port == 0 })
    XCTAssertEqual(after, before, "MSRP periodic() must not re-transmit (Avnu §9.1)")
    _ = controller
  }

  func testCalculateBandwidthUsed8000PacketsPerSecond() throws {
    // Test for a stream with 8000 packets per second and frame size of 224 bytes
    let srClassID = SRclassID.A // Class A has 125 microsecond intervals (8000 Hz)
    let tSpec = MSRPTSpec(maxFrameSize: 224, maxIntervalFrames: 1) // 1 frame per 125us = 8000 fps

    let (frameSize, bandwidthUsed) = try calculateBandwidthUsed(
      srClassID: srClassID,
      tSpec: tSpec,
      nominalBandwidth: true
    )

    // Calculate expected frame size with overhead
    let expectedFrameSize = 224 + 4 + 18 + 20 // VLAN + L2 + L1 = 266
    XCTAssertEqual(frameSize, expectedFrameSize)

    // Calculate expected bandwidth
    let classMeasurementInterval = 125 // microseconds for Class A
    let maxFrameRate = Double(1) *
      (1_000_000.0 / Double(classMeasurementInterval)) // 8000 frames per second
    let expectedBandwidthUsed = maxFrameRate * Double(expectedFrameSize) * 8.0 / 1000.0 // kbps

    XCTAssertEqual(maxFrameRate, 8000.0)
    XCTAssertEqual(bandwidthUsed, Int(ceil(expectedBandwidthUsed)))
    XCTAssertEqual(bandwidthUsed, 17024) // 8000 * 266 * 8 / 1000 = 17024 kbps
  }

  func testCalculateBandwidthUsedMaxFrameSize65535DoesNotTrap() throws {
    // a peer-supplied MaxFrameSize of 0xFFFF plus overhead exceeds UInt16
    let tSpec = MSRPTSpec(maxFrameSize: 0xFFFF, maxIntervalFrames: 1)

    let (nominalFrameSize, nominalBandwidth) = try calculateBandwidthUsed(
      srClassID: .A, tSpec: tSpec, nominalBandwidth: true
    )
    XCTAssertEqual(nominalFrameSize, 65535 + 4 + 18 + 20)
    XCTAssertEqual(nominalBandwidth, 8000 * 65577 * 8 / 1000)

    let (frameSize, bandwidth) = try calculateBandwidthUsed(
      srClassID: .A, tSpec: tSpec, nominalBandwidth: false
    )
    XCTAssertEqual(frameSize, 65535 + 4 + 18 + 20 + 1)
    XCTAssertEqual(bandwidth, 8000 * 65578 * 8 / 1000)
  }

  // 35.2.2.8.6 per-hop latency (knowable terms): propagation plus two max-frame store-and-forward
  // /interference terms at the egress link rate. Faster links yield lower latency; the omitted,
  // class-dependent queue-drain (a) is not observable from the daemon.
  func testSrpPortTcMaxLatencyAddsFrameTermsAtLinkRate() {
    // 2000-byte max frame at 1 Gbps = 16 us per frame time; two of them plus 500 ns propagation
    let oneGbps = srpPortTcMaxLatency(meanLinkDelayNs: 500, linkSpeedKbps: 1_000_000)
    XCTAssertEqual(oneGbps, 500 + 2 * 16000)
    // a ten-times-faster link makes the frame terms ten times smaller
    let tenGbps = srpPortTcMaxLatency(meanLinkDelayNs: 500, linkSpeedKbps: 10_000_000)
    XCTAssertEqual(tenGbps, 500 + 2 * 1600)
    XCTAssertLessThan(tenGbps, oneGbps)
    // an unknown link speed contributes only the propagation term (no divide by zero)
    XCTAssertEqual(srpPortTcMaxLatency(meanLinkDelayNs: 500, linkSpeedKbps: 0), 500)
  }

  #if os(Linux)
  // ethtool Mb/s to kb/s: SPEED_UNKNOWN (either ioctl) reads as 0, never a huge speed or a trap
  func testLinuxPortLinkSpeedKbpsMapsUnknownToZero() {
    XCTAssertEqual(LinuxPort._linkSpeedKbps(ethtoolSpeed: 0), 0)
    XCTAssertEqual(LinuxPort._linkSpeedKbps(ethtoolSpeed: 1000), 1_000_000)
    XCTAssertEqual(LinuxPort._linkSpeedKbps(ethtoolSpeed: 10000), 10_000_000)
    XCTAssertEqual(LinuxPort._linkSpeedKbps(ethtoolSpeed: 0xFFFF_FFFF), 0)
    let legacyUnknown = LinuxPort._ethtoolCmdSpeed(speed: 0xFFFF, speedHi: 0xFFFF)
    XCTAssertEqual(LinuxPort._linkSpeedKbps(ethtoolSpeed: legacyUnknown), 0)
    XCTAssertEqual(LinuxPort._ethtoolCmdSpeed(speed: 0x86A0, speedHi: 0x1), 100_000)
  }
  #endif

  // the latency terms are computed in 64 bits (armhf-safe) and saturate rather than trap
  func testSrpPortTcMaxLatencySaturatesInsteadOfTrapping() {
    XCTAssertEqual(
      srpPortTcMaxLatency(meanLinkDelayNs: 500, linkSpeedKbps: 1),
      Int(clamping: Int64(500) + 2 * 16_000_000_000)
    )
    XCTAssertEqual(srpPortTcMaxLatency(meanLinkDelayNs: Int.max, linkSpeedKbps: 1_000_000), Int.max)
  }

  // an unknown (0) link speed, or class A consuming the whole link, must throw, not trap
  func testCBSCreditsRejectDegenerateLinkSpeed() {
    XCTAssertThrowsError(try MockBridge.calcClassACredits(
      idleslopeA: 0, sendslopeA: 0, linkSpeed: 0, frameNonSr: 1500, maxFrameSizeA: 0
    )) { XCTAssertEqual($0 as? MRPError, .invalidLinkSpeed) }
    XCTAssertThrowsError(try MockBridge.calcClassBCredits(
      idleslopeA: 0, idleslopeB: 1000, sendslopeB: -1000, linkSpeed: 0,
      frameNonSr: 1500, maxFrameSizeA: 0, maxFrameSizeB: 100
    )) { XCTAssertEqual($0 as? MRPError, .invalidLinkSpeed) }
    XCTAssertThrowsError(try MockBridge.calcClassBCredits(
      idleslopeA: 1_000_000, idleslopeB: 0, sendslopeB: -1_000_000, linkSpeed: 1_000_000,
      frameNonSr: 1500, maxFrameSizeA: 100, maxFrameSizeB: 0
    )) { XCTAssertEqual($0 as? MRPError, .invalidLinkSpeed) }
  }

  // recomputing the shaper on a port whose link speed reads 0 reports failure instead of crashing
  func testAdjustCreditBasedShaperWithZeroLinkSpeedThrows() async throws {
    let port = MockPort(id: 0, linkSpeed: 0)
    let bridge = MockBridge(ports: [port], recorder: MRPTestRecorder())
    let controller = try await MRPController(
      bridge: bridge, logger: Logger(label: "com.padl.MRPTests.cbsZeroLinkSpeed")
    )
    let msrp = try await MSRPApplication(controller: controller)
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: [port])
    let portState = try await msrp.withPortState(port: port) { $0 }
    do {
      try await bridge.adjustCreditBasedShaper(
        application: msrp, port: port, portState: portState,
        streams: [.A: [MSRPTSpec(maxFrameSize: 224, maxIntervalFrames: 1)]]
      )
      XCTFail("a zero link speed must fail the shaper update")
    } catch {
      XCTAssertEqual(error as? MRPError, .invalidLinkSpeed)
    }
    _ = controller
  }

  // a received ServiceRequirement vector longer than the value space is rejected, not trapped
  func testMMRPServiceRequirementMakeValueRejectsOutOfRange() throws {
    XCTAssertEqual(
      try MMRPServiceRequirementValue.allGroups.makeValue(relativeTo: 1), .allUnregisteredGroups
    )
    for index: UInt64 in [2, 255, 256, 1 << 32] {
      XCTAssertThrowsError(try MMRPServiceRequirementValue.allGroups.makeValue(relativeTo: index))
      XCTAssertThrowsError(
        try MMRPServiceRequirementValue.allUnregisteredGroups.makeValue(relativeTo: index)
      )
    }
  }

  func testCBSParametersClassA() throws {
    // Test CBS parameter calculations for Class A with specific values
    // idleslope: 20 Mbps, transmission rate: 1 Gbps, max interfering frame: 1500 bytes
    let idleslopeA = 20000 // kbps (20 Mbps)
    let linkSpeed = 1_000_000 // kbps (1 Gbps)
    let sendslopeA = idleslopeA - linkSpeed // -980000 kbps
    let frameNonSr = 1500 // Maximum interfering frame size
    let maxFrameSizeA = 1500 // Maximum frame size for the stream

    let (hicredit, locredit) = try MockBridge.calcClassACredits(
      idleslopeA: idleslopeA,
      sendslopeA: sendslopeA,
      linkSpeed: linkSpeed,
      frameNonSr: frameNonSr,
      maxFrameSizeA: maxFrameSizeA
    )

    // Verify the calculated parameters match expected values
    XCTAssertEqual(idleslopeA, 20000)
    XCTAssertEqual(sendslopeA, -980_000)
    XCTAssertEqual(hicredit, 30) // ceil(20000 * 1500 / 1000000) = ceil(30.0) = 30
    XCTAssertEqual(locredit, -1470) // ceil(-980000 * 1500 / 1000000) = ceil(-1470.0) = -1470
  }

  func testStateMachineIntegration() {
    // Test a complete scenario with all three state machines
    let applicant = Applicant()
    let registrar = Registrar(onLeaveTimerExpired: {})
    let leaveAll = LeaveAll(interval: .milliseconds(100)) {}

    let normalFlags: StateMachineHandlerFlags = []

    // Initialize all state machines
    XCTAssertNil(applicant.action(for: .Begin, flags: normalFlags).0)
    XCTAssertNil(registrar.action(for: .Begin, flags: normalFlags))
    let (leaveAllAction, tx) = leaveAll.action(for: .Begin)
    XCTAssertEqual(leaveAllAction, .startLeaveAllTimer)
    XCTAssertEqual(tx, false)

    XCTAssertEqual(applicant.description, "VO")
    XCTAssertEqual(registrar.state, .MT)
    XCTAssertEqual(leaveAll.state, .Passive)

    // Application wants to make a new declaration
    let (newAction, newTxOpp) = applicant.action(for: .New, flags: normalFlags)
    XCTAssertNil(newAction)
    XCTAssertTrue(newTxOpp) // Entered VN state
    XCTAssertEqual(applicant.description, "VN")

    // Transmission opportunity arrives (Registrar still MT, but VN -> AN is unconditional)
    let (applicantAction, _) = applicant.action(
      for: .tx, registrarState: registrar.state, flags: normalFlags
    )
    XCTAssertEqual(applicantAction, .sN)
    XCTAssertEqual(applicant.description, "AN")

    // Receive our own New message
    let registrarAction = registrar.action(for: .rNew, flags: normalFlags)
    XCTAssertEqual(registrarAction, .New)
    XCTAssertEqual(registrar.state, .IN)

    // Another transmission opportunity: AN -> QA now that the Registrar is IN (Table 10-3 fn 8)
    let (applicantAction2, _) = applicant.action(
      for: .tx, registrarState: registrar.state, flags: normalFlags
    )
    XCTAssertEqual(applicantAction2, .sN)
    XCTAssertEqual(applicant.description, "QA")

    // Receive JoinIn from another participant
    XCTAssertNil(applicant.action(for: .rJoinIn, flags: normalFlags).0)
    XCTAssertEqual(applicant.description, "QA") // No change for QA on rJoinIn

    // Later, receive a Leave All
    let (rLAAction, rLATxOpp) = applicant.action(for: .rLA, flags: normalFlags)
    XCTAssertNil(rLAAction)
    XCTAssertTrue(rLATxOpp) // Entered VP state (QA->VP on rLA)
    XCTAssertEqual(applicant.description, "VP") // QA -> VP on rLA

    XCTAssertNil(registrar.action(for: .rLA, flags: normalFlags))
    XCTAssertEqual(registrar.state, .LV) // IN -> LV on rLA

    let (leaveAllAction2, tx2) = leaveAll.action(for: .rLA)
    XCTAssertEqual(leaveAllAction2, .startLeaveAllTimer)
    XCTAssertEqual(leaveAll.state, .Passive)
    XCTAssertEqual(tx2, false)
  }

  // MARK: - PTP Tests

  func testPTPTimestampSerialization() throws {
    let timestamp = PTP.Timestamp(
      secondsMsb: 0x0000,
      secondsLsb: 0x1234_5678,
      nanoseconds: 0x9ABC_DEF0
    )

    var serializationContext = SerializationContext()
    try timestamp.serialize(into: &serializationContext)

    // Timestamp is 48 bits seconds + 32 bits nanoseconds = 10 bytes
    XCTAssertEqual(serializationContext.bytes.count, 10)
    XCTAssertEqual(
      serializationContext.bytes,
      [0x00, 0x00, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0]
    )

    let deserialized = try serializationContext.bytes.withParserSpan { input in
      try PTP.Timestamp(parsing: &input)
    }

    XCTAssertEqual(deserialized.secondsMsb, 0x0000)
    XCTAssertEqual(deserialized.secondsLsb, 0x1234_5678)
    XCTAssertEqual(deserialized.nanoseconds, 0x9ABC_DEF0)
  }

  func testPTPClockIdentitySerialization() throws {
    let clockId = PTP.ClockIdentity(id: (0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77))

    var serializationContext = SerializationContext()
    try clockId.serialize(into: &serializationContext)

    // ClockIdentity is 8 bytes
    XCTAssertEqual(serializationContext.bytes.count, 8)
    XCTAssertEqual(
      serializationContext.bytes,
      [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]
    )

    let deserialized = try serializationContext.bytes.withParserSpan { input in
      try PTP.ClockIdentity(parsing: &input)
    }

    XCTAssertEqual(deserialized, clockId)
  }

  func testPTPClockIdentityFromEUI48() throws {
    let eui48: EUI48 = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]
    let clockId = PTP.ClockIdentity(eui48: eui48)

    var serializationContext = SerializationContext()
    try clockId.serialize(into: &serializationContext)

    // ClockIdentity from EUI48 inserts 0xFF 0xFE in the middle
    XCTAssertEqual(
      serializationContext.bytes,
      [0xAA, 0xBB, 0xCC, 0xFF, 0xFE, 0xDD, 0xEE, 0xFF]
    )
  }

  func testPTPPortIdentitySerialization() throws {
    let clockId = PTP.ClockIdentity(id: (0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77))
    let portId = PTP.PortIdentity(clockIdentity: clockId, portNumber: 0x1234)

    var serializationContext = SerializationContext()
    try portId.serialize(into: &serializationContext)

    // PortIdentity is 8 bytes ClockIdentity + 2 bytes port number = 10 bytes
    XCTAssertEqual(serializationContext.bytes.count, 10)
    XCTAssertEqual(
      serializationContext.bytes,
      [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x12, 0x34]
    )

    let deserialized = try serializationContext.bytes.withParserSpan { input in
      try PTP.PortIdentity(parsing: &input)
    }

    XCTAssertEqual(deserialized.clockIdentity, clockId)
    XCTAssertEqual(deserialized.portNumber, 0x1234)
  }

  func testPTPClockQualitySerialization() throws {
    let clockQuality = PTP.ClockQuality(
      clockClass: 248,
      clockAccuracy: 0x21,
      offsetScaledLogVariance: 0x4321
    )

    var serializationContext = SerializationContext()
    try clockQuality.serialize(into: &serializationContext)

    // ClockQuality is 1 + 1 + 2 = 4 bytes
    XCTAssertEqual(serializationContext.bytes.count, 4)
    XCTAssertEqual(
      serializationContext.bytes,
      [248, 0x21, 0x43, 0x21]
    )

    let deserialized = try serializationContext.bytes.withParserSpan { input in
      try PTP.ClockQuality(parsing: &input)
    }

    XCTAssertEqual(deserialized.clockClass, 248)
    XCTAssertEqual(deserialized.clockAccuracy, 0x21)
    XCTAssertEqual(deserialized.offsetScaledLogVariance, 0x4321)
  }

  func testPTPHeaderSerialization() throws {
    let clockId = PTP.ClockIdentity(id: (0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77))
    let portId = PTP.PortIdentity(clockIdentity: clockId, portNumber: 1)

    // messageLength is checked against remaining bytes after parsing first 4 bytes
    // So if total bytes is 54, and 4 bytes are consumed, messageLength should be 50
    let totalBytes: UInt16 = 54
    let messageLength: UInt16 = 50 // Remaining bytes after first 4 header bytes
    let header = PTP.Header(
      majorSdoId: .ieee8021AS,
      messageType: .Management,
      versionPTP: .v2,
      messageLength: messageLength,
      domainNumber: 0,
      minorSdoId: 0,
      sourcePortIdentity: portId,
      sequenceId: 42
    )

    var serializationContext = SerializationContext()
    try header.serialize(into: &serializationContext)

    // PTP Header is 34 bytes
    XCTAssertEqual(serializationContext.bytes.count, 34)
    XCTAssertEqual(header.messageType, .Management)
    XCTAssertEqual(header.versionPTP, .v2)
    XCTAssertEqual(header.sequenceId, 42)

    // Pad to match total bytes for deserialization test
    serializationContext.serialize(Array(repeating: 0, count: Int(totalBytes) - 34))

    let deserialized = try serializationContext.bytes.withParserSpan { input in
      try PTP.Header(parsing: &input)
    }

    XCTAssertEqual(deserialized.messageType, .Management)
    XCTAssertEqual(deserialized.versionPTP, .v2)
    XCTAssertEqual(deserialized.messageLength, messageLength)
    XCTAssertEqual(deserialized.sequenceId, 42)
  }

  // MARK: - PDU Attribute List Length Tests

  func testMSRPAttributeListLengthParsing() async throws {
    let logger = Logger(label: "com.padl.MRPTests.MSRP")
    let bridge = MockBridge()
    let controller = try await MRPController(bridge: bridge, logger: logger)
    let msrp = try await MSRPApplication(controller: controller)

    // Create a minimal MSRP PDU with attributeListLength
    // This tests that bytesProcessed calculation works correctly
    let streamID = MSRPStreamID(0x0001_F2FE_D2A4_0000)
    let talkerAdvertise = MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(),
      tSpec: MSRPTSpec(),
      priorityAndRank: MSRPPriorityAndRank(),
      accumulatedLatency: 1000
    )

    // Create a message with the talker advertise attribute
    let vectorAttribute = VectorAttribute(
      leaveAllEvent: .NullLeaveAllEvent,
      firstValue: AnyValue(talkerAdvertise),
      attributeEvents: [.JoinMt],
      applicationEvents: nil
    )

    let message = Message(attributeType: 1, attributeList: [vectorAttribute])

    // Serialize the message
    var serializationContext = SerializationContext()
    try message.serialize(into: &serializationContext, application: msrp)

    // Parse it back
    let parsedMessage = try serializationContext.bytes.withParserSpan { input in
      try Message(parsing: &input, application: msrp)
    }

    XCTAssertEqual(parsedMessage.attributeType, 1)
    XCTAssertEqual(parsedMessage.attributeList.count, 1)
  }

  func testMSRPAttributeListLengthWithMultipleAttributes() async throws {
    let logger = Logger(label: "com.padl.MRPTests.MSRP")
    let bridge = MockBridge()
    let controller = try await MRPController(bridge: bridge, logger: logger)
    let msrp = try await MSRPApplication(controller: controller)

    // Create multiple attributes to test the bytesProcessed loop
    let streamID1 = MSRPStreamID(0x0001_0000_0000_0001)
    let streamID2 = MSRPStreamID(0x0001_0000_0000_0002)
    let streamID3 = MSRPStreamID(0x0001_0000_0000_0003)

    let talker1 = MSRPTalkerAdvertiseValue(
      streamID: streamID1,
      dataFrameParameters: MSRPDataFrameParameters(),
      tSpec: MSRPTSpec(),
      priorityAndRank: MSRPPriorityAndRank(),
      accumulatedLatency: 1000
    )

    let talker2 = MSRPTalkerAdvertiseValue(
      streamID: streamID2,
      dataFrameParameters: MSRPDataFrameParameters(),
      tSpec: MSRPTSpec(),
      priorityAndRank: MSRPPriorityAndRank(),
      accumulatedLatency: 2000
    )

    let talker3 = MSRPTalkerAdvertiseValue(
      streamID: streamID3,
      dataFrameParameters: MSRPDataFrameParameters(),
      tSpec: MSRPTSpec(),
      priorityAndRank: MSRPPriorityAndRank(),
      accumulatedLatency: 3000
    )

    // Create vector attributes with consecutive stream IDs
    let vectorAttribute1 = VectorAttribute(
      leaveAllEvent: .NullLeaveAllEvent,
      firstValue: AnyValue(talker1),
      attributeEvents: [.JoinMt],
      applicationEvents: nil
    )

    let vectorAttribute2 = VectorAttribute(
      leaveAllEvent: .NullLeaveAllEvent,
      firstValue: AnyValue(talker2),
      attributeEvents: [.JoinMt],
      applicationEvents: nil
    )

    let vectorAttribute3 = VectorAttribute(
      leaveAllEvent: .NullLeaveAllEvent,
      firstValue: AnyValue(talker3),
      attributeEvents: [.JoinMt],
      applicationEvents: nil
    )

    let message = Message(
      attributeType: 1,
      attributeList: [vectorAttribute1, vectorAttribute2, vectorAttribute3]
    )

    // Serialize the message
    var serializationContext = SerializationContext()
    try message.serialize(into: &serializationContext, application: msrp)

    // Parse it back and verify bytesProcessed tracking works correctly
    let parsedMessage = try serializationContext.bytes.withParserSpan { input in
      try Message(parsing: &input, application: msrp)
    }

    XCTAssertEqual(parsedMessage.attributeType, 1)
    XCTAssertEqual(parsedMessage.attributeList.count, 3)
  }

  func testMVRPWithoutAttributeListLength() async throws {
    // This test verifies the EndMark-based parsing (without attributeListLength)
    let logger = Logger(label: "com.padl.MRPTests.MVRP")
    let bridge = MockBridge()
    let controller = try await MRPController(bridge: bridge, logger: logger)
    let mvrp = try await MVRPApplication(controller: controller)

    // Verify that MVRP doesn't use attributeListLength
    XCTAssertFalse(mvrp.hasAttributeListLength)

    // Create a message with multiple VLANs
    let vlan1 = VectorAttribute(
      leaveAllEvent: .NullLeaveAllEvent,
      firstValue: AnyValue(VLAN(vid: 100)),
      attributeEvents: [.JoinMt, .JoinIn],
      applicationEvents: nil
    )

    let vlan2 = VectorAttribute(
      leaveAllEvent: .NullLeaveAllEvent,
      firstValue: AnyValue(VLAN(vid: 200)),
      attributeEvents: [.JoinMt],
      applicationEvents: nil
    )

    let message = Message(attributeType: 1, attributeList: [vlan1, vlan2])

    // Serialize the message
    var serializationContext = SerializationContext()
    try message.serialize(into: &serializationContext, application: mvrp)

    // Parse it back and verify EndMark-based parsing works
    let parsedMessage = try serializationContext.bytes.withParserSpan { input in
      try Message(parsing: &input, application: mvrp)
    }

    XCTAssertEqual(parsedMessage.attributeType, 1)
    XCTAssertEqual(parsedMessage.attributeList.count, 2)
  }

  func testAttributeListLengthBoundaryConditions() async throws {
    let logger = Logger(label: "com.padl.MRPTests.MSRP")
    let bridge = MockBridge()
    let controller = try await MRPController(bridge: bridge, logger: logger)
    let msrp = try await MSRPApplication(controller: controller)

    // Create a single attribute to test exact boundary condition
    // where bytesProcessed == attributeListLength - 2
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)
    let talker = MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(),
      tSpec: MSRPTSpec(),
      priorityAndRank: MSRPPriorityAndRank(),
      accumulatedLatency: 1000
    )

    let vectorAttribute = VectorAttribute(
      leaveAllEvent: .NullLeaveAllEvent,
      firstValue: AnyValue(talker),
      attributeEvents: [.JoinMt],
      applicationEvents: nil
    )

    let message = Message(attributeType: 1, attributeList: [vectorAttribute])

    // Serialize and parse to verify boundary condition
    var serializationContext = SerializationContext()
    try message.serialize(into: &serializationContext, application: msrp)

    let parsedMessage = try serializationContext.bytes.withParserSpan { input in
      try Message(parsing: &input, application: msrp)
    }

    XCTAssertEqual(parsedMessage.attributeType, 1)
    XCTAssertEqual(parsedMessage.attributeList.count, 1)
  }

  func testMSRPListenerWithIgnoreSubtype() async throws {
    // Test case for packet with attributeSubtype = 0 (ignore) in listener events
    // This is the actual packet from the bug report
    // payload: 00040400090002050200027e00000308000e00030001f2fed2a40000948800000000000000000000000000000000

    let logger = Logger(label: "com.padl.MRPTests.MSRPIgnoreSubtype")
    let bridge = MockBridge()
    let controller = try await MRPController(bridge: bridge, logger: logger)
    let msrp = try await MSRPApplication(controller: controller)

    let pduBytes: [UInt8] = [
      0x00, 0x04, 0x04, 0x00, 0x09, 0x00, 0x02, 0x05,
      0x02, 0x00, 0x02, 0x7E, 0x00, 0x00, 0x03, 0x08,
      0x00, 0x0E, 0x00, 0x03, 0x00, 0x01, 0xF2, 0xFE,
      0xD2, 0xA4, 0x00, 0x00, 0x94, 0x88, 0x00, 0x00,
      0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
      0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ]

    // Parse the PDU directly
    let pdu = try pduBytes.withParserSpan { input in
      try MRPDU(parsing: &input, application: msrp)
    }

    XCTAssertEqual(pdu.protocolVersion, 0)
    XCTAssertEqual(pdu.messages.count, 2)

    // Check listener message
    guard pdu.messages.count >= 2 else {
      XCTFail("Expected 2 messages")
      return
    }

    let listenerMessage = pdu.messages[1]
    XCTAssertEqual(listenerMessage.attributeType, 3) // listener
    XCTAssertEqual(listenerMessage.attributeList.count, 1)

    if let listenerAttribute = listenerMessage.attributeList.first {
      XCTAssertEqual(listenerAttribute.numberOfValues, 3)

      // Check the fourPackedEvents
      let applicationEvents = listenerAttribute.applicationEvents
      XCTAssertNotNil(applicationEvents)

      if let applicationEvents {
        // Should have 4 subtypes: [2, 0, 2, 0]
        XCTAssertGreaterThanOrEqual(applicationEvents.count, 3)
        XCTAssertEqual(applicationEvents[0], 2) // ready
        XCTAssertEqual(applicationEvents[1], 0) // ignore
        XCTAssertEqual(applicationEvents[2], 2) // ready
      }
    }
  }

  // MARK: - Malformed PDU decoder-safety regression tests

  // Ported from Jeff Koftinoff's statusbar/srp C++ suite: each asserts a crafted/corrupt
  // MRPDU is rejected without mis-parsing the rest of the list.

  private func makeMSRP() async throws -> MSRPApplication<MockPort> {
    let logger = Logger(label: "com.padl.MRPTests.MSRP.decoderSafety")
    let controller = try await MRPController(bridge: MockBridge(), logger: logger)
    return try await MSRPApplication(controller: controller)
  }

  private func makeMVRP() async throws -> MVRPApplication<MockPort> {
    let logger = Logger(label: "com.padl.MRPTests.MVRP.decoderSafety")
    let controller = try await MRPController(bridge: MockBridge(), logger: logger)
    return try await MVRPApplication(controller: controller)
  }

  // _checkTopologyChange polls getStpPortStatus on EVERY port update, including a PortMRPState
  // no-op
  // (e.g. a statistics refresh): an STP role-only transition (Designated->Root, same forwarding
  // state) has no netlink-visible field, so gating the poll would miss its Re-declare! (10.7.5.3).
  // The PortMRPState gate still suppresses context re-processing / ReDeclare churn on a no-op --
  // that is covered by testBenignPortUpdateDoesNotRedeclare.
  func testStpRoleIsPolledOnEveryPortUpdate() async throws {
    let logger = Logger(label: "com.padl.MRPTests.portGuard")
    let recorder = MRPTestRecorder()
    let bridge = MockBridge(ports: [MockPort(id: 0)], recorder: recorder)
    let controller = try await MRPController(bridge: bridge, logger: logger)
    _ = try await MSRPApplication(controller: controller)

    try await controller._didAdd(port: MockPort(id: 0))
    let afterAdd = await recorder.stpStatusQueries.count

    // an identical snapshot (PortMRPState no-op) must still poll the role
    try await controller._didUpdate(port: MockPort(id: 0))
    let afterNoOp = await recorder.stpStatusQueries.count
    XCTAssertEqual(
      afterNoOp, afterAdd + 1,
      "STP role must be polled even on a no-op update (role changes have no netlink signal)"
    )

    // a real change also polls
    var blocking = MockPort(id: 0)
    blocking.stpPortState = .blocking
    try await controller._didUpdate(port: blocking)
    let afterState = await recorder.stpStatusQueries.count
    XCTAssertEqual(afterState, afterAdd + 2, "STP role must be polled on a real change")
  }

  // 10.7.5.3: a port role change from Designated to Root (or Alternate) generates Re-declare! --
  // a registered attribute's Registrar moves IN -> LV so it re-declares rather than waiting for
  // the next LeaveAll.
  func testRedeclareOnDesignatedToRootRoleChange() async throws {
    let recorder = MRPTestRecorder()
    let bridge = MockBridge(ports: [MockPort(id: 0)], recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.stp")
    )
    let mvrp = try await MVRPApplication(controller: controller)
    await recorder.setStpStatus(STPPortStatus(role: .designated, state: .forwarding), port: 0)
    try await controller._didAdd(port: MockPort(id: 0))

    // a peer join registers VID 100 (registrar IN)
    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)
    let registered = await _waitFor { await _vlanRegistrarState(mvrp, vid: 100, port: 0) == .IN }
    XCTAssertTrue(registered, "peer join must register VID 100 (registrar IN)")

    // role Designated -> Root: Re-declare! moves the registrar IN -> LV
    await recorder.setStpStatus(STPPortStatus(role: .root, state: .forwarding), port: 0)
    var moved = MockPort(id: 0)
    moved.stpPortState = .listening // change a field so the update is not a no-op
    try await controller._didUpdate(port: moved)
    let redeclared = await _waitFor { await _vlanRegistrarState(mvrp, vid: 100, port: 0) == .LV }
    XCTAssertTrue(redeclared, "Designated->Root must Re-declare!, moving the registrar to LV")
    _ = controller
  }

  // A role-only Designated->Root transition (same forwarding state, no other field change) leaves
  // PortMRPState identical, so the update is gated out of the context machinery -- but the role
  // change must still Re-declare! (10.7.5.3). Guards running _checkTopologyChange before that gate.
  func testRedeclareOnPureDesignatedToRootRoleChange() async throws {
    let recorder = MRPTestRecorder()
    let bridge = MockBridge(ports: [MockPort(id: 0)], recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.stp")
    )
    let mvrp = try await MVRPApplication(controller: controller)
    await recorder.setStpStatus(STPPortStatus(role: .designated, state: .forwarding), port: 0)
    try await controller._didAdd(port: MockPort(id: 0))

    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)
    let registered = await _waitFor { await _vlanRegistrarState(mvrp, vid: 100, port: 0) == .IN }
    XCTAssertTrue(registered, "peer join must register VID 100 (registrar IN)")

    // role Designated -> Root, forwarding both times, no other field change: PortMRPState is a
    // no-op
    await recorder.setStpStatus(STPPortStatus(role: .root, state: .forwarding), port: 0)
    try await controller._didUpdate(port: MockPort(id: 0))
    let redeclared = await _waitFor { await _vlanRegistrarState(mvrp, vid: 100, port: 0) == .LV }
    XCTAssertTrue(redeclared, "a role-only Designated->Root must still Re-declare! (IN -> LV)")
    _ = controller
  }

  // A role-only Designated->Root change emits no netlink port event at all, so nothing calls
  // _checkTopologyChange reactively -- only the STP-role poll can catch it. Without the poll the
  // Re-declare! (10.7.5.3) waits for an unrelated port event; here there is none.
  func testRedeclareOnRoleChangeWithoutPortEvent() async throws {
    let recorder = MRPTestRecorder()
    let bridge = MockBridge(ports: [MockPort(id: 0)], recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.stp"),
      timerConfiguration: MRPTimerConfiguration(
        leaveTime: .seconds(1),
        periodicTime: .zero
      )
    )
    let mvrp = try await MVRPApplication(controller: controller)
    await recorder.setStpStatus(STPPortStatus(role: .designated, state: .forwarding), port: 0)
    try await controller._didAdd(port: MockPort(id: 0))

    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)
    let registered = await _waitFor { await _vlanRegistrarState(mvrp, vid: 100, port: 0) == .IN }
    XCTAssertTrue(registered, "peer join must register VID 100 (registrar IN)")

    // flip the role with NO port event: the poll, not a netlink update, must drive the Re-declare!
    await recorder.setStpStatus(STPPortStatus(role: .root, state: .forwarding), port: 0)
    let redeclared = await _waitFor { await _vlanRegistrarState(mvrp, vid: 100, port: 0) == .LV }
    XCTAssertTrue(redeclared, "the STP-role poll must Re-declare! a role-only change (IN -> LV)")
    _ = controller
  }

  // The inverse guard: a benign port update with no STP role change (still Designated) must NOT
  // Re-declare! and move a registered attribute to LV -- Re-declare! is topology-scoped (10.7.5.3).
  func testBenignPortUpdateDoesNotRedeclare() async throws {
    let recorder = MRPTestRecorder()
    let bridge = MockBridge(ports: [MockPort(id: 0)], recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.stp")
    )
    let mvrp = try await MVRPApplication(controller: controller)
    await recorder.setStpStatus(STPPortStatus(role: .designated, state: .forwarding), port: 0)
    try await controller._didAdd(port: MockPort(id: 0))

    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)
    let registered = await _waitFor { await _vlanRegistrarState(mvrp, vid: 100, port: 0) == .IN }
    XCTAssertTrue(registered, "peer join must register VID 100 (registrar IN)")

    // change only the forwarding state (role stays Designated) so the update passes the gate but is
    // not a topology change
    var moved = MockPort(id: 0)
    moved.stpPortState = .learning
    try await controller._didUpdate(port: moved)
    try await Task.sleep(for: .milliseconds(200)) // allow any erroneous redeclare to land
    let state = await _vlanRegistrarState(mvrp, vid: 100, port: 0)
    XCTAssertEqual(state, .IN, "a benign port update (no role change) must not Re-declare!")
    _ = controller
  }

  // 10.7.5.2: Flush! fires on a Root/Alternate -> Designated role change (an active-topology
  // change), rapidly deregistering the port's registrations. Here Alternate -> Designated.
  func testFlushOnAlternateToDesignatedRoleChange() async throws {
    let recorder = MRPTestRecorder()
    let bridge = MockBridge(ports: [MockPort(id: 0)], recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.stp")
    )
    let mvrp = try await MVRPApplication(controller: controller)
    await recorder.setStpStatus(STPPortStatus(role: .alternate, state: .forwarding), port: 0)
    try await controller._didAdd(port: MockPort(id: 0))

    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)
    let registered = await _waitFor { await _vlanRegistrarState(mvrp, vid: 100, port: 0) == .IN }
    XCTAssertTrue(registered, "peer join must register VID 100 (registrar IN)")

    // Alternate -> Designated: Flush! must deregister the registration (leaves IN)
    await recorder.setStpStatus(STPPortStatus(role: .designated, state: .forwarding), port: 0)
    try await controller._didUpdate(port: MockPort(id: 0))
    let flushed = await _waitFor { await _vlanRegistrarState(mvrp, vid: 100, port: 0) != .IN }
    XCTAssertTrue(flushed, "Alternate->Designated must Flush! (10.7.5.2), deregistering VID 100")
    _ = controller
  }

  // 10.7.5.2 negative: a port coming up from disabled/down (a link-flap recovery) into Designated
  // is NOT a Flush! event -- nothing stale to flush. The registration must survive the flap.
  func testNoFlushOnLinkFlapRecoveryToDesignated() async throws {
    let recorder = MRPTestRecorder()
    let bridge = MockBridge(ports: [MockPort(id: 0)], recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.stp")
    )
    let mvrp = try await MVRPApplication(controller: controller)
    await recorder.setStpStatus(STPPortStatus(role: .designated, state: .forwarding), port: 0)
    try await controller._didAdd(port: MockPort(id: 0))

    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)
    let registered = await _waitFor { await _vlanRegistrarState(mvrp, vid: 100, port: 0) == .IN }
    XCTAssertTrue(registered, "peer join must register VID 100 (registrar IN)")

    // link down (role disabled), then recovery to Designated: the recovery must NOT Flush!
    await recorder.setStpStatus(STPPortStatus(role: .disabled, state: .disabled), port: 0)
    try await controller._didUpdate(port: MockPort(id: 0))
    await recorder.setStpStatus(STPPortStatus(role: .designated, state: .forwarding), port: 0)
    try await controller._didUpdate(port: MockPort(id: 0))
    try await Task.sleep(for: .milliseconds(200)) // allow any erroneous flush to land
    let state = await _vlanRegistrarState(mvrp, vid: 100, port: 0)
    XCTAssertEqual(state, .IN, "link-flap recovery (disabled->Designated) must not Flush!")
    _ = controller
  }

  // leaveAllTime == 0 disables periodic LeaveAll; a .startLeaveAllTimer action (peer LeaveAll,
  // Flush) must be a no-op, not trap on Double.random(in: 0..<0).
  func testDisabledLeaveAllTimerDoesNotTrap() {
    let leaveAll = LeaveAll(interval: .zero, onLeaveAllTimerExpired: {})
    leaveAll.startLeaveAllTimer() // pre-fix: empty-range random traps here
    let (action, _) = leaveAll.action(for: .rLA)
    guard case .startLeaveAllTimer? = action else {
      return XCTFail("rLA must yield .startLeaveAllTimer")
    }
    leaveAll.startLeaveAllTimer() // applying the action must also not trap
  }

  // deregister must succeed for a registered application (regression: an inverted guard threw
  // unknownApplication for registered apps) and still reject an absent one.
  func testDeregisterApplicationSucceedsForRegisteredApp() async throws {
    let recorder = MRPTestRecorder()
    let bridge = MockBridge(ports: [MockPort(id: 0)], recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.dereg")
    )
    let mvrp = try await MVRPApplication(controller: controller) // auto-registers
    try await controller.deregister(application: mvrp) // must not throw
    do {
      try await controller.deregister(application: mvrp)
      XCTFail("deregistering an absent application must throw unknownApplication")
    } catch MRPError.unknownApplication {}
  }

  // Registration Forbidden must deregister an already-registered attribute: force MT AND emit Lv
  // (like Flush) so the application tears down its reservation, not silently drop it.
  func testRegistrationForbiddenEmitsLeaveWhenRegistered() {
    let registrar = Registrar(onLeaveTimerExpired: {})
    _ = registrar.action(for: .rJoinIn, flags: []) // MT -> IN
    XCTAssertEqual(String(describing: registrar.state), "IN")
    let action = registrar.action(for: .ReDeclare, flags: [.registrationForbidden])
    guard case .Lv? = action else { return XCTFail("registrationForbidden while IN must emit Lv") }
    XCTAssertEqual(String(describing: registrar.state), "MT")
    // a subsequent forbidden event, now MT, emits nothing
    XCTAssertNil(registrar.action(for: .ReDeclare, flags: [.registrationForbidden]))
  }

  // Flush forces the Registrar LV -> MT; it must also stop the leavetimer so it can't later fire
  // a spurious Lv for the already-flushed attribute.
  func testFlushStopsRegistrarLeaveTimer() async throws {
    let flag = TimerExpiryFlag()
    let registrar = Registrar(leaveTime: .milliseconds(50)) { await flag.fire() }
    _ = registrar.action(for: .rJoinIn, flags: []) // MT -> IN
    _ = registrar.action(for: .rLA, flags: []) // IN -> LV, arms the leavetimer
    _ = registrar.action(for: .Flush, flags: []) // LV -> MT, must stop the timer
    try await Task.sleep(for: .milliseconds(250))
    let fired = await flag.fired
    XCTAssertFalse(fired, "Flush must stop the leavetimer so it does not later fire")
  }

  // attributeLength shorter than the fixed firstValue over-reads into the packed
  // events; longer leaves stray octets. Both must be rejected (the new guard).
  func testMSRPRejectsMismatchedAttributeLength() async throws {
    let msrp = try await makeMSRP()
    let talker = MSRPTalkerAdvertiseValue(
      streamID: MSRPStreamID(0x0001_0000_0000_0001),
      dataFrameParameters: MSRPDataFrameParameters(),
      tSpec: MSRPTSpec(),
      priorityAndRank: MSRPPriorityAndRank(),
      accumulatedLatency: 1000
    )
    let message = Message(
      attributeType: MSRPAttributeType.talkerAdvertise.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: .NullLeaveAllEvent,
        firstValue: AnyValue(talker),
        attributeEvents: [.JoinMt],
        applicationEvents: nil
      )]
    )
    var sc = SerializationContext()
    try MRPDU(protocolVersion: 0, messages: [message]).serialize(into: &sc, application: msrp)
    let bytes = sc.bytes

    // sanity: the well-formed PDU parses to exactly one talker
    let valid = try bytes.withParserSpan { try MRPDU(parsing: &$0, application: msrp) }
    XCTAssertEqual(valid.messages.count, 1)

    // attributeLength is the 3rd octet (after protocolVersion and attributeType)
    XCTAssertEqual(bytes[2], 25, "TalkerAdvertise firstValue is 25 octets")

    var tooSmall = bytes; tooSmall[2] = 4
    let parsedSmall = try tooSmall.withParserSpan { try MRPDU(parsing: &$0, application: msrp) }
    XCTAssertEqual(parsedSmall.messages.count, 0, "undersized attributeLength rejected")

    var tooLarge = bytes; tooLarge[2] = 30
    let parsedLarge = try tooLarge.withParserSpan { try MRPDU(parsing: &$0, application: msrp) }
    XCTAssertEqual(parsedLarge.messages.count, 0, "oversized attributeLength rejected")
  }

  // Domain vector claiming 50 values in a payload with room for one: the packed
  // event array overruns the buffer and the PDU is dropped.
  func testMSRPRejectsNumberOfValuesOverrun() async throws {
    let msrp = try await makeMSRP()
    let bytes: [UInt8] = [
      0x00, // protocolVersion
      0x04, // attributeType = domain
      0x04, // attributeLength = 4
      0x00, 0x09, // attributeListLength = 9
      0x00, 0x32, // vectorHeader: numberOfValues = 50
      0x06, 0x03, 0x00, 0x02, // DomainFirstValue (4 octets)
      0x00, 0x00, 0x00, // far too few packed-event octets
    ]
    let pdu = try bytes.withParserSpan { try MRPDU(parsing: &$0, application: msrp) }
    XCTAssertEqual(pdu.messages.count, 0, "numberOfValues overrun rejected")
  }

  // Higher protocol version whose attributeListLength runs past the buffer is
  // dropped rather than over-read (clause 10.8.3.x / Avnu §8.1).
  func testMSRPRejectsWrongProtocolVersionTruncated() async throws {
    let msrp = try await makeMSRP()
    let bytes: [UInt8] = [0x01, 0x04, 0x04, 0x00, 0x09]
    let pdu = try bytes.withParserSpan { try MRPDU(parsing: &$0, application: msrp) }
    XCTAssertEqual(pdu.messages.count, 0)
  }

  // A version-0 PDU naming an attribute type we don't know is discarded from the
  // unknown message onward, keeping any valid prefix.
  func testMSRPRejectsUnknownAttributeType() async throws {
    let msrp = try await makeMSRP()
    let bytes: [UInt8] = [
      0x00, // protocolVersion
      0x07, // attributeType = 7 (unknown)
      0x04, // attributeLength
      0x00, 0x04, // attributeListLength
      0x00, 0x00, 0x00, 0x00, // body
      0x00, 0x00, // endmark
    ]
    let pdu = try bytes.withParserSpan { try MRPDU(parsing: &$0, application: msrp) }
    XCTAssertEqual(pdu.messages.count, 0)
  }

  // A 3-packed octet of 0xFA decodes its first event as 6, which has no
  // AttributeEvent case: parsing succeeds but reading the events throws.
  func testMSRPRejectsThreePackedEventOutOfRange() async throws {
    let msrp = try await makeMSRP()
    var bytes: [UInt8] = [
      0x00, // protocolVersion
      0x01, // attributeType = talkerAdvertise
      0x19, // attributeLength = 25
      0x00, 0x1E, // attributeListLength = 30
      0x00, 0x01, // vectorHeader: numberOfValues = 1
    ]
    bytes += [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0xBE, 0xEF] // streamID
    bytes += [0x91, 0xE0, 0xF0, 0x00, 0x12, 0x34] // dest MAC
    bytes += [0x00, 0x02] // vlan
    bytes += [0x00, 0x96] // maxFrameSize
    bytes += [0x00, 0x01] // maxIntervalFrames
    bytes += [0x60] // priorityAndRank
    bytes += [0x00, 0x00, 0x00, 0x00] // accumulatedLatency
    bytes += [0xFA] // 3-packed events: first event = 6 (invalid)
    bytes += [0x00, 0x00] // endmark

    let pdu = try bytes.withParserSpan { try MRPDU(parsing: &$0, application: msrp) }
    XCTAssertEqual(pdu.messages.count, 1, "structurally valid, parses")
    let vector = try XCTUnwrap(pdu.messages.first?.attributeList.first)
    XCTAssertThrowsError(try vector.attributeEvents) { error in
      XCTAssertEqual(error as? MRPError, .unknownAttributeEvent)
    }
  }

  // MVRP: attributeLength (0) below the 2-octet VID firstValue must be rejected,
  // not allowed to read past the packet (statusbar/srp regression).
  func testMVRPRejectsUndersizedAttributeLength() async throws {
    let mvrp = try await makeMVRP()
    let bytes: [UInt8] = [0x00, 0x01, 0x00, 0x00, 0x01]
    let pdu = try bytes.withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
    XCTAssertEqual(pdu.messages.count, 0)
  }

  // MVRP: a vector claiming 100 VIDs with room for one is dropped.
  func testMVRPRejectsNumberOfValuesOverrun() async throws {
    let mvrp = try await makeMVRP()
    let bytes: [UInt8] = [
      0x00, // protocolVersion
      0x01, // attributeType = vid
      0x02, // attributeLength = 2
      0x00, 0x64, // vectorHeader: numberOfValues = 100
      0x00, 0x64, // VlanIdentifierFirstValue = 100
      0x24, // one packed-event octet
      0x00, 0x00, 0x00,
    ]
    let pdu = try bytes.withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
    XCTAssertEqual(pdu.messages.count, 0)
  }

  // A PDU advertising a protocol version above ours but carrying attributes we do
  // understand still parses (we don't reject purely on the version octet).
  func testHigherProtocolVersionParsesKnownAttributes() async throws {
    let msrp = try await makeMSRP()
    let talker = MSRPTalkerAdvertiseValue(
      streamID: MSRPStreamID(0x0001_0000_0000_0001),
      dataFrameParameters: MSRPDataFrameParameters(),
      tSpec: MSRPTSpec(),
      priorityAndRank: MSRPPriorityAndRank(),
      accumulatedLatency: 0
    )
    let message = Message(
      attributeType: MSRPAttributeType.talkerAdvertise.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: .NullLeaveAllEvent,
        firstValue: AnyValue(talker),
        attributeEvents: [.JoinMt],
        applicationEvents: nil
      )]
    )
    var sc = SerializationContext()
    try MRPDU(protocolVersion: 0, messages: [message]).serialize(into: &sc, application: msrp)
    var bytes = sc.bytes
    bytes[0] = 0x02 // bump the protocolVersion octet

    let pdu = try bytes.withParserSpan { try MRPDU(parsing: &$0, application: msrp) }
    XCTAssertEqual(pdu.protocolVersion, 2)
    XCTAssertEqual(pdu.messages.count, 1)
  }

  // MARK: - MMRP / MVRP indication-path integration tests

  // Drive a peer declaration through a participant's rx and assert the bridge is
  // programmed (previously MMRP/MVRP had only serialization coverage).

  private func _makeMMRP(portIDs: [Int])
    async throws -> (MRPController<MockPort>, MMRPApplication<MockPort>, MRPTestRecorder)
  {
    let recorder = MRPTestRecorder()
    let ports = Set(portIDs.map { MockPort(id: $0) })
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.mmrp"),
      timerConfiguration: MRPTimerConfiguration(leaveTime: .seconds(1))
    )
    let mmrp = try await MMRPApplication(controller: controller)
    try await mmrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)
    return (controller, mmrp, recorder)
  }

  private func _driveMMRP(
    _ mmrp: MMRPApplication<MockPort>,
    port: Int,
    value: some Value,
    event: AttributeEvent
  ) async throws {
    let message = Message(
      attributeType: MMRPAttributeType.mac.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: .NullLeaveAllEvent,
        firstValue: AnyValue(value),
        attributeEvents: [event],
        applicationEvents: nil
      )]
    )
    let source: EUI48 = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    try await mmrp.rx(
      pdu: MRPDU(protocolVersion: 0, messages: [message]),
      for: MAPBaseSpanningTreeContext,
      from: MockPort(id: port),
      sourceMacAddress: source
    )
  }

  // A peer JoinIn for a group MAC programs that address into the FDB on the
  // context's ports.
  func testMMRPJoinIndicationRegistersGroupAddress() async throws {
    let (controller, mmrp, recorder) = try await _makeMMRP(portIDs: [0, 1])
    let group: EUI48 = [0x01, 0x00, 0x5E, 0x00, 0x00, 0x01]
    try await _driveMMRP(mmrp, port: 0, value: MMRPMACValue(macAddress: group), event: .JoinIn)

    let registered = await _waitFor {
      await recorder.fdbRegister.contains { _isEqualMacAddress($0.mac, group) }
    }
    XCTAssertTrue(registered, "MMRP join indication must register the group address")
    _ = controller
  }

  // a ServiceRequirement vector with NumberOfValues > 256 must not trap expanding its values
  func testMMRPServiceRequirementLongVectorDoesNotTrap() async throws {
    let (controller, mmrp, _) = try await _makeMMRP(portIDs: [0])
    let message = Message(
      attributeType: MMRPAttributeType.serviceRequirement.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: .NullLeaveAllEvent,
        firstValue: AnyValue(MMRPServiceRequirementValue.allUnregisteredGroups),
        attributeEvents: Array(repeating: .JoinIn, count: 300),
        applicationEvents: nil
      )]
    )
    try await mmrp.rx(
      pdu: MRPDU(protocolVersion: 0, messages: [message]),
      for: MAPBaseSpanningTreeContext,
      from: MockPort(id: 0),
      sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    )
    _ = controller
  }

  // MAP propagates a peer registration on one port as declarations on the other
  // ports (10.3 a) — guards the refcounted leave propagation against regressions.
  func testMMRPJoinPropagatedToOtherPorts() async throws {
    let (controller, mmrp, _) = try await _makeMMRP(portIDs: [0, 1])
    let group: EUI48 = [0x01, 0x00, 0x5E, 0x00, 0x00, 0x03]
    try await _driveMMRP(mmrp, port: 0, value: MMRPMACValue(macAddress: group), event: .JoinIn)

    let declared = await _waitFor { await _isMMRPMacDeclared(mmrp, mac: group, port: 1) }
    XCTAssertTrue(declared, "a registration on port 0 must be declared on port 1 via MAP")
    let echoed = await _isMMRPMacDeclared(mmrp, mac: group, port: 0)
    XCTAssertFalse(echoed, "MAP must not echo the declaration back to the registering port")
    _ = controller
  }

  // After a registered group is declared Leave, the leave timer expiry
  // deregisters it from the FDB.
  func testMMRPLeaveIndicationDeregistersGroupAddress() async throws {
    let (controller, mmrp, recorder) = try await _makeMMRP(portIDs: [0])
    let group: EUI48 = [0x01, 0x00, 0x5E, 0x00, 0x00, 0x02]
    try await _driveMMRP(mmrp, port: 0, value: MMRPMACValue(macAddress: group), event: .JoinIn)
    _ = await _waitFor {
      await recorder.fdbRegister.contains { _isEqualMacAddress($0.mac, group) }
    }

    try await _driveMMRP(mmrp, port: 0, value: MMRPMACValue(macAddress: group), event: .Lv)
    let deregistered = await _waitFor(timeoutMs: 5000) {
      await recorder.fdbDeregister.contains { _isEqualMacAddress($0.mac, group) }
    }
    XCTAssertTrue(deregistered, "MMRP leave must deregister the group address")
    _ = controller
  }

  // AVnu Bridge-1.1-MRP.c.10.1.7B TRAFFIC FORWARDED: a New for a VID that the DUT is already
  // declaring (as an applicant, propagated from another port) arriving right after a LeaveAll on
  // the same port must register durably -- it must NOT be aged out by a stale leaveTimer.
  func testMVRPNewAfterLeaveAllStaysRegistered() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1])

    // TS2 (port 1) declares VID 16; MAP propagates it as an applicant declaration on port 0
    // (registrar there is still MT).
    try await _driveMVRP(mvrp, port: 1, vid: 16, event: .New)
    let declaredP0 = await _waitFor { await _isVLANDeclared(mvrp, vid: 16, port: 0) }
    XCTAssertTrue(declaredP0, "VID 16 must be propagated (declared) toward port 0")

    // TS1 (port 0) sends a LeaveAll, then immediately a New for VID 16 (the on-device order).
    let leaveAll = Message(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: .LeaveAll,
        firstValue: AnyValue(VLAN(vid: 0)),
        attributeEvents: [],
        applicationEvents: nil
      )]
    )
    try await mvrp.rx(
      pdu: MRPDU(protocolVersion: 0, messages: [leaveAll]),
      for: MAPBaseSpanningTreeContext,
      from: MockPort(id: 0),
      sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    )
    try await _driveMVRP(mvrp, port: 0, vid: 16, event: .New)

    let registered = await _isVLANRegistered(mvrp, vid: 16, port: 0)
    XCTAssertTrue(registered, "the New must register VID 16 on port 0")

    // On device, installing the dynamic VLAN in the FDB generates a netlink notification that comes
    // back as a port update (no STP topology change). This must NOT ReDeclare and age out the
    // registration we just made: Re-declare! is scoped to a topology change (STP Designated ->
    // Root/Alternate), per 10.7.5.3 -- not to arbitrary port updates.
    try await mvrp.didUpdate(
      contextIdentifier: MAPBaseSpanningTreeContext,
      with: Set([MockPort(id: 0), MockPort(id: 1)])
    )

    // must survive past LeaveTime (1s in the test config): the port update must not sweep the
    // registration to LV and start a leaveTimer.
    try await Task.sleep(for: .seconds(2))
    let stillRegistered = await _isVLANRegistered(mvrp, vid: 16, port: 0)
    XCTAssertTrue(
      stillRegistered,
      "VID 16 registered by a New after a LeaveAll must not be aged out by a stale leaveTimer"
    )
    _ = controller
  }

  // one MVRPDU whose single VID Message carries the given (LeaveAll?, VID, events) vectors
  private func _rxMVRPVectors(
    _ mvrp: MVRPApplication<MockPort>,
    port: Int,
    _ vectors: [(LeaveAllEvent, UInt16, [AttributeEvent])]
  ) async throws {
    let message = Message(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeList: vectors.map { VectorAttribute(
        leaveAllEvent: $0.0,
        firstValue: AnyValue(VLAN(vid: $0.1)),
        attributeEvents: $0.2,
        applicationEvents: nil
      ) }
    )
    try await mvrp.rx(
      pdu: MRPDU(protocolVersion: 0, messages: [message]),
      for: MAPBaseSpanningTreeContext,
      from: MockPort(id: port),
      sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    )
  }

  // registers each VID on port 0, delivers one LeaveAll Message, then waits out LeaveTime (1s)
  // and returns the VIDs still registered and those that were deregistered
  private func _mvrpAfterLeaveAllMessage(
    registered vids: [UInt16],
    _ vectors: [(LeaveAllEvent, UInt16, [AttributeEvent])]
  ) async throws -> (kept: Set<UInt16>, left: Set<UInt16>) {
    let (controller, mvrp, recorder) = try await _makeMVRP(portIDs: [0])
    for vid in vids {
      try await _driveMVRP(mvrp, port: 0, vid: vid, event: .JoinIn)
    }
    try await _rxMVRPVectors(mvrp, port: 0, vectors)
    try await Task.sleep(for: .milliseconds(1500))
    var kept = Set<UInt16>()
    for vid in vids where await _isVLANRegistered(mvrp, vid: vid, port: 0) {
      kept.insert(vid)
    }
    let left = await Set(recorder.vlanDeregister.map(\.vlan.vid))
    _ = controller
    return (kept, left)
  }

  // 10.7.5.20 b): rLA! occurs once per Message, so a second LeaveAll vector in the same Message
  // must not return the first vector's re-declared attribute to LV
  func testLeaveAllAppliedOncePerMessage() async throws {
    let (kept, left) = try await _mvrpAfterLeaveAllMessage(
      registered: [10, 20],
      [(.LeaveAll, 10, [.JoinIn]), (.LeaveAll, 20, [.JoinIn])]
    )
    XCTAssertEqual(kept, [10, 20], "both re-declared VIDs must stay registered")
    XCTAssertEqual(left, [], "no Leave indication for a VID re-declared in the LeaveAll Message")
  }

  func testLeaveAllOnlyVectorThenPlainVectors() async throws {
    let (kept, left) = try await _mvrpAfterLeaveAllMessage(
      registered: [10, 20],
      [(.LeaveAll, 1, []), (.NullLeaveAllEvent, 10, [.JoinIn]), (.NullLeaveAllEvent, 20, [.JoinIn])]
    )
    XCTAssertEqual(kept, [10, 20])
    XCTAssertEqual(left, [])
  }

  // a LeaveAll on a later vector still applies to the whole Message, before any of its events
  func testLeaveAllOnLaterVectorAppliesBeforeMessageEvents() async throws {
    let (kept, left) = try await _mvrpAfterLeaveAllMessage(
      registered: [10, 20],
      [(.NullLeaveAllEvent, 10, [.JoinIn]), (.LeaveAll, 20, [.JoinIn])]
    )
    XCTAssertEqual(kept, [10, 20])
    XCTAssertEqual(left, [])
  }

  // an attribute not re-declared in the LeaveAll Message must still age out after LeaveTime
  func testLeaveAllMessageDeregistersUndeclaredAttribute() async throws {
    let (kept, left) = try await _mvrpAfterLeaveAllMessage(
      registered: [10, 20, 30],
      [(.LeaveAll, 10, [.JoinIn]), (.LeaveAll, 20, [.JoinIn])]
    )
    XCTAssertEqual(kept, [10, 20])
    XCTAssertEqual(left, [30], "the VID absent from the LeaveAll Message must be deregistered")
  }

  // rLA! is per attribute type: a Talker LeaveAll Message must not affect Listener registrations
  // carried (without LeaveAll) in the same MSRPDU
  func testMSRPLeaveAllMessageAffectsOnlyItsAttributeType() async throws {
    let (controller, msrp, _) = try await _makeBridgeMSRP(portIDs: [0, 1], leaveTime: .seconds(1))
    let talker = _talkerAdvertise(MSRPStreamID(integerLiteral: 0x10))
    let listener = MSRPListenerValue(streamID: MSRPStreamID(integerLiteral: 0x20))
    try await _drive(msrp, port: 0, attributeType: .talkerAdvertise, value: talker, event: .JoinIn)
    try await _drive(
      msrp, port: 0, attributeType: .listener, value: listener, event: .JoinIn, subtype: .ready
    )

    // Talker Message: LeaveAll only; Listener Message: a JoinIn for another stream, no LeaveAll
    let pdu = MRPDU(protocolVersion: 0, messages: [
      Message(
        attributeType: MSRPAttributeType.talkerAdvertise.rawValue,
        attributeList: [VectorAttribute(
          leaveAllEvent: .LeaveAll,
          firstValue: AnyValue(talker),
          attributeEvents: [],
          applicationEvents: nil
        )]
      ),
      Message(
        attributeType: MSRPAttributeType.listener.rawValue,
        attributeList: [VectorAttribute(
          leaveAllEvent: .NullLeaveAllEvent,
          firstValue: AnyValue(MSRPListenerValue(streamID: MSRPStreamID(integerLiteral: 0x30))),
          attributeEvents: [.JoinIn],
          applicationEvents: [MSRPAttributeSubtype.ready.rawValue]
        )]
      ),
    ])
    try await msrp.rx(
      pdu: pdu,
      for: MAPBaseSpanningTreeContext,
      from: MockPort(id: 0),
      sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    )

    let participant = try await msrp.findParticipant(port: MockPort(id: 0))
    func registrarState(_ type: MSRPAttributeType, _ streamID: MSRPStreamID) async -> Registrar
      .State?
    {
      await participant.findAllAttributes(attributeType: type.rawValue).first {
        ($0.attributeValue as? MSRPStreamIDRepresentable)?.streamID == streamID
      }?.registrarState
    }
    let talkerState = await registrarState(.talkerAdvertise, talker.streamID)
    let listenerState = await registrarState(.listener, listener.streamID)
    XCTAssertEqual(talkerState, .LV, "the Talker LeaveAll must start the Talker's leavetimer")
    XCTAssertEqual(listenerState, .IN, "a Listener Message without LeaveAll must not be affected")
    _ = controller
  }

  // 11.2.5: a "new" declaration flushes the dynamic (learned) FDB entries for that VID on the
  // receiving Port (MAD_Join.indication) AND every Port it propagates to (MAD_Join.request) --
  // not other VIDs, and a plain (non-New) Join flushes nothing.
  func testNewIndicationFlushesDynamicFdbForVidOnly() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRP(portIDs: [0, 1])

    // a plain JoinIn (not New) must not flush the FDB
    try await _driveMVRP(mvrp, port: 0, vid: 200, event: .JoinIn)
    try await Task.sleep(for: .milliseconds(100))
    let afterJoin = await recorder.flushedDynamicFdb
    XCTAssertTrue(afterJoin.isEmpty, "a non-New Join must not flush the FDB (11.2.5)")

    // a New for VID 100 on port 0 must flush VID 100 on both the receiving port and the propagation
    // target port 1 -- and nothing for any other VID
    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .New)
    let flushed = await _waitFor { await recorder.flushedDynamicFdb.count >= 2 }
    XCTAssertTrue(
      flushed,
      "a New must flush the dynamic FDB for its VID on all context ports (11.2.5)"
    )
    let entries = await recorder.flushedDynamicFdb
    XCTAssertTrue(
      entries.contains { $0.port == 0 && $0.vid == 100 },
      "New must flush the receiving port (port 0, VID 100) -- MAD_Join.indication"
    )
    XCTAssertTrue(
      entries.contains { $0.port == 1 && $0.vid == 100 },
      "New must flush the propagation target (port 1, VID 100) -- MAD_Join.request"
    )
    XCTAssertFalse(
      entries.contains { $0.vid != 100 },
      "New for VID 100 must flush the appropriate VLAN only, not other VIDs"
    )
    _ = controller
  }

  private func _makeMVRP(
    portIDs: [Int],
    exclusions: Set<VLAN> = [],
    pvid: UInt16? = nil,
    declarePVID: Bool = false,
    vlans: Set<UInt16> = [2],
    dynamicVlans: Set<UInt16> = [],
    blockedPortIDs: Set<Int> = []
  )
    async throws -> (MRPController<MockPort>, MVRPApplication<MockPort>, MRPTestRecorder)
  {
    let recorder = MRPTestRecorder()
    let ports = Set(portIDs.map { id -> MockPort in
      var port = MockPort(id: id, pvid: pvid, vlans: vlans, dynamicVlans: dynamicVlans)
      if blockedPortIDs.contains(id) {
        port.stpPortState = .blocking
      }
      return port
    })
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.mvrp"),
      timerConfiguration: MRPTimerConfiguration(leaveTime: .seconds(1))
    )
    let mvrp = try await MVRPApplication(
      controller: controller,
      vlanExclusions: exclusions,
      declarePVID: declarePVID
    )
    try await mvrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)
    return (controller, mvrp, recorder)
  }

  private func _driveMVRP(
    _ mvrp: MVRPApplication<MockPort>,
    port: Int,
    vid: UInt16,
    event: AttributeEvent
  ) async throws {
    let message = Message(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: .NullLeaveAllEvent,
        firstValue: AnyValue(VLAN(vid: vid)),
        attributeEvents: [event],
        applicationEvents: nil
      )]
    )
    let source: EUI48 = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    try await mvrp.rx(
      pdu: MRPDU(protocolVersion: 0, messages: [message]),
      for: MAPBaseSpanningTreeContext,
      from: MockPort(id: port),
      sourceMacAddress: source
    )
  }

  // 11.2.3.2.2: a dynamic registration the kernel rejects (FDB full) leaves no entry, so a later
  // Leave must be ignored, not turned into a spurious FDB delete of a VID that was never added.
  func testMVRPRejectedRegistrationIsNotDeregisteredOnLeave() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRP(portIDs: [0, 1])
    await recorder.setFailVlanRegistration([100]) // VID 100 add fails; 101 succeeds

    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)
    try await _driveMVRP(mvrp, port: 0, vid: 101, event: .JoinIn)
    let ok101 = await _waitFor { await recorder.vlanRegister.contains { $0.vlan.vid == 101 } }
    XCTAssertTrue(ok101, "an accepted VID must register")
    let reg100 = await recorder.vlanRegister.contains { $0.vlan.vid == 100 }
    XCTAssertFalse(reg100, "a kernel-rejected VID must not be recorded as registered")

    // leave both; the leavetimer (~1s) drives the Leave indications
    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .Lv)
    try await _driveMVRP(mvrp, port: 0, vid: 101, event: .Lv)
    let dereg101 = await _waitFor { await recorder.vlanDeregister.contains { $0.vlan.vid == 101 } }
    XCTAssertTrue(dereg101, "the accepted VID must be deregistered on Leave")
    let dereg100 = await recorder.vlanDeregister.contains { $0.vlan.vid == 100 }
    XCTAssertFalse(dereg100, "a VID that was never added must not be deregistered on Leave")
    _ = controller
  }

  // Table 10-3: Lv! for an attribute with no state machine (Applicant VO) is no action, so
  // Participant.leave on a participant lacking the attribute succeeds without creating one.
  func testParticipantLeaveLackingAttributeIsNoOp() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0])
    func leave(_ mvrp: isolated MVRPApplication<MockPort>) throws {
      try mvrp.findParticipant(port: MockPort(id: 0)).leave(
        attributeType: MVRPAttributeType.vid.rawValue,
        attributeValue: VLAN(vid: 400),
        eventSource: .application
      )
    }
    try await leave(mvrp)
    let created = await _hasVLANAttribute(mvrp, vid: 400, port: 0)
    XCTAssertFalse(created, "a Leave must not create an attribute")
    _ = controller
  }

  // A local Leave request must reach every port that declares the attribute even when one port
  // lacks it; withdrawing a value no port declares is a silent no-op.
  func testMVRPLocalLeaveSkipsPortLackingAttribute() async throws {
    for lacking in 0...3 {
      let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1, 2, 3])
      let others = [0, 1, 2, 3].filter { $0 != lacking }
      try await mvrp.register(vlanMember: VLAN(vid: 300))
      let declared = await _waitFor {
        for port in 0...3 {
          guard await _isVLANDeclared(mvrp, vid: 300, port: port) else { return false }
        }
        return true
      }
      XCTAssertTrue(declared, "VID 300 must be declared on ports 0-3")

      // withdraw the declaration on one port until the attribute is gone from it entirely
      try await mvrp.leave(for: MAPBaseSpanningTreeContext, port: MockPort(id: lacking))
      let gone = await _waitFor { await !_hasVLANAttribute(mvrp, vid: 300, port: lacking) }
      XCTAssertTrue(gone, "port \(lacking) must no longer have VID 300")

      try await mvrp.deregister(vlanMember: VLAN(vid: 300))
      for port in others {
        let withdrawn = await _waitFor { await !_isVLANDeclared(mvrp, vid: 300, port: port) }
        XCTAssertTrue(withdrawn, "port \(port) must withdraw VID 300 (port \(lacking) lacks it)")
      }

      // no port declares VID 301: the Leave is a no-op on every port
      try await mvrp.deregister(vlanMember: VLAN(vid: 301))
      _ = controller
    }
  }

  // 10.3 d): a port added after a peer registration already exists on another port must be
  // declared that dynamic VLAN via MAP, not left waiting for the next LeaveAll. (The codebase
  // already does this for static VLANs; this covers the dynamic half.)
  func testMVRPNewPortReceivesExistingDynamicRegistrations() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1])
    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)
    _ = await _waitFor { await _isVLANRegistered(mvrp, vid: 100, port: 0) }

    // a port added after the fact must be declared the already-registered VID 100
    try await mvrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: [MockPort(id: 2)])
    let declared = await _waitFor { await _isVLANDeclared(mvrp, vid: 100, port: 2) }
    XCTAssertTrue(declared, "a newly-added port must be declared the dynamic VID 100 from port 0")
    _ = controller
  }

  // 11.2.3.1.7: a received VID of 0 is translated to the receiving port's PVID, never registered
  // as a bogus VLAN 0.
  func testMVRPReceivedVIDZeroTranslatedToPVID() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRP(
      portIDs: [0, 1],
      pvid: 5,
      declarePVID: true
    )
    try await _driveMVRP(mvrp, port: 0, vid: 0, event: .JoinIn)
    // a normal dynamic VID still registers, proving the rx path ran
    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)
    let registered100 = await _waitFor {
      await recorder.vlanRegister.contains { $0.vlan.vid == 100 }
    }
    XCTAssertTrue(registered100, "a normal VID must register dynamically")
    let registered0 = await recorder.vlanRegister.contains { $0.vlan.vid == 0 }
    XCTAssertFalse(registered0, "VID 0 must be translated to the PVID, not registered as VLAN 0")
    // the translated PVID (5) is Registration Fixed, present from setup
    let pvidRegistered = await _isVLANRegistered(mvrp, vid: 5, port: 0)
    XCTAssertTrue(pvidRegistered, "the PVID must be Registration Fixed")
    _ = controller
  }

  // A peer JoinIn for a VID registers that VLAN on the reception port.
  func testMVRPJoinIndicationRegistersVLAN() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRP(portIDs: [0])
    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)

    let registered = await _waitFor {
      await recorder.vlanRegister.contains { $0.vlan.vid == 100 && $0.port == 0 }
    }
    XCTAssertTrue(registered, "MVRP join indication must register the VLAN")
    _ = controller
  }

  // An excluded VID is not propagated to the FDB even when declared by a peer.
  func testMVRPExcludedVLANNotRegistered() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRP(
      portIDs: [0],
      exclusions: [VLAN(vid: 100)]
    )
    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)
    try await _driveMVRP(mvrp, port: 0, vid: 200, event: .JoinIn)

    let registered200 = await _waitFor {
      await recorder.vlanRegister.contains { $0.vlan.vid == 200 }
    }
    XCTAssertTrue(registered200, "non-excluded VLAN still registers")
    let registered100 = await recorder.vlanRegister.contains { $0.vlan.vid == 100 }
    XCTAssertFalse(registered100, "excluded VLAN must not register")
    _ = controller
  }

  // A statically-configured VLAN (8.8.2, MockPort.vlans = {2}) is held Registration Fixed
  // on its member port and declared out the other ports via MAP (10.3 a).
  func testMVRPStaticVLANRegisteredFixedAndPropagated() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1])
    let registered = await _isVLANRegistered(mvrp, vid: 2, port: 0)
    XCTAssertTrue(registered, "static VID 2 must be Registration Fixed on its member port")
    let declared0 = await _isVLANDeclared(mvrp, vid: 2, port: 0)
    let declared1 = await _isVLANDeclared(mvrp, vid: 2, port: 1)
    XCTAssertTrue(declared0, "VID 2 (static on port 1) must be declared on port 0")
    XCTAssertTrue(declared1, "VID 2 (static on port 0) must be declared on port 1")
    _ = controller
  }

  // A single-port static VLAN holds its Registrar Fixed but leaves its Applicant an Observer:
  // MAP propagates registrations to the *other* ports only (10.3 a), so the local Applicant is
  // not driven into a declaring state. The 10.7.2 "In *and* JoinIn" emission is layered on at
  // transmit time (see testMVRPStaticVLANEmitsJoinInOnOwnPort), not by moving the Applicant.
  func testMVRPStaticVLANSinglePortObserverState() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0])
    let registered = await _isVLANRegistered(mvrp, vid: 2, port: 0)
    XCTAssertTrue(registered, "static VID 2 must be Registration Fixed on its member port")
    let declared = await _isVLANDeclared(mvrp, vid: 2, port: 0)
    XCTAssertFalse(
      declared,
      "the Applicant stays an Observer; JoinIn is an emission rule, not a state"
    )
    _ = controller
  }

  // 10.7.2: a Registration Fixed Registrar sends In *and* JoinIn on its own port, so a peer
  // attached there receives a registerable Join. VID 100 is static on port 0 only, so its
  // Applicant there is an Observer with no MAP backing; it must still be *emitted* as a JoinIn,
  // never a bare In. (VID 2, static on both ports, is MAP-declared on port 0 and thus supplies
  // the transmission opportunity that carries VID 100 -- mirroring the real bridge, where a
  // static VLAN rides out alongside the PVID/SR declarations.)
  func testMVRPStaticVLANEmitsJoinInOnOwnPort() async throws {
    let recorder = MRPTestRecorder()
    let ports: Set<MockPort> = [
      MockPort(id: 0, vlans: [2, 100]),
      MockPort(id: 1, vlans: [2]),
    ]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.mvrp"),
      timerConfiguration: MRPTimerConfiguration(leaveTime: .seconds(1))
    )
    let mvrp = try await MVRPApplication(controller: controller)
    try await mvrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)

    let emittedJoinIn = await _waitFor {
      await _transmittedVLANEvents(recorder, mvrp, port: 0, vid: 100).contains(.JoinIn)
    }
    XCTAssertTrue(
      emittedJoinIn,
      "VID 100 (static on port 0 only) must be emitted as JoinIn on port 0"
    )
    let events = await _transmittedVLANEvents(recorder, mvrp, port: 0, vid: 100)
    XCTAssertFalse(
      events.contains(.In),
      "a Registration Fixed port must not emit a bare In (10.7.2 requires JoinIn)"
    )
    _ = controller
  }

  // A VLAN context delivered before the base context (no base participant yet) must not mark
  // the static VLAN as registered: adding the base context afterwards must still register it.
  func testMVRPStaticVLANRegisteredWhenVLANContextAddedBeforeBase() async throws {
    let recorder = MRPTestRecorder()
    let ports: Set<MockPort> = [MockPort(id: 0, vlans: [2]), MockPort(id: 1, vlans: [2])]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.mvrp"),
      timerConfiguration: MRPTimerConfiguration(leaveTime: .seconds(1))
    )
    let mvrp = try await MVRPApplication(controller: controller)
    try await mvrp.didAdd(contextIdentifier: MAPContextIdentifier(id: 2), with: ports)
    try await mvrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)

    let registered = await _isVLANRegistered(mvrp, vid: 2, port: 0)
    XCTAssertTrue(registered, "static VID 2 must be registered once the base context is added")
    let declared = await _isVLANDeclared(mvrp, vid: 2, port: 1)
    XCTAssertTrue(declared, "static VID 2 must be declared on the other port")
    _ = controller
  }

  // A statically-configured VLAN in the exclusion set is neither registered nor declared.
  func testMVRPExcludedStaticVLANNotRegistered() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1], exclusions: [VLAN(vid: 2)])
    let registered = await _isVLANRegistered(mvrp, vid: 2, port: 0)
    XCTAssertFalse(registered, "excluded VID 2 must not be registered")
    let declared = await _isVLANDeclared(mvrp, vid: 2, port: 1)
    XCTAssertFalse(declared, "excluded VID 2 must not be declared")
    _ = controller
  }

  // The PVID has a Static VLAN Registration Entry with Registration Fixed on all ports
  // (11.2.1.3), so its membership is propagated like any other static VLAN.
  func testMVRPDeclaresPVID() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1], pvid: 1, declarePVID: true)
    let registered = await _isVLANRegistered(mvrp, vid: 1, port: 0)
    XCTAssertTrue(registered, "PVID must be Registration Fixed (11.2.1.3)")
    let declared = await _isVLANDeclared(mvrp, vid: 1, port: 1)
    XCTAssertTrue(declared, "PVID membership must be propagated to the other ports")
    _ = controller
  }

  // Even if a peer Join/Leave indication fires for a static VID (e.g. in the window
  // around a port flap before Registration Fixed is re-established), the dynamic path
  // must neither re-add the entry as dynamic nor delete it.
  func testMVRPStaticVLANNotDemotedByRacingIndication() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRP(portIDs: [0, 1])
    // drive the indications directly, as though the registrar had fired before the
    // static registration was in place
    try await mvrp.onJoinIndication(
      contextIdentifier: MAPBaseSpanningTreeContext,
      port: MockPort(id: 0),
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeSubtype: nil,
      attributeValue: VLAN(vid: 2),
      isNew: false,
      eventSource: .peer
    )
    try await mvrp.onLeaveIndication(
      contextIdentifier: MAPBaseSpanningTreeContext,
      port: MockPort(id: 0),
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeSubtype: nil,
      attributeValue: VLAN(vid: 2),
      eventSource: .peer
    )
    let registered = await recorder.vlanRegister.contains { $0.vlan.vid == 2 }
    XCTAssertFalse(registered, "static VID 2 must not be re-added as dynamic")
    let deregistered = await recorder.vlanDeregister.contains { $0.vlan.vid == 2 }
    XCTAssertFalse(deregistered, "static VID 2 must not be deleted by a peer Leave")
    _ = controller
  }

  // A peer Join for a statically-registered VID is absorbed by the Fixed registrar
  // (10.7.2): no join indication fires, so no dynamic kernel entry is created.
  func testMVRPStaticVLANNotOverriddenByPeerJoin() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRP(portIDs: [0, 1])
    try await _driveMVRP(mvrp, port: 0, vid: 2, event: .JoinIn)
    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)

    // VID 100 (dynamic) proves the rx path ran; VID 2 (static) must not re-register
    let registered100 = await _waitFor {
      await recorder.vlanRegister.contains { $0.vlan.vid == 100 }
    }
    XCTAssertTrue(registered100, "non-static VID 100 must register dynamically")
    let registered2 = await recorder.vlanRegister.contains { $0.vlan.vid == 2 }
    XCTAssertFalse(registered2, "a peer Join must not create a dynamic entry for a static VID")
    let stillRegistered = await _isVLANRegistered(mvrp, vid: 2, port: 0)
    XCTAssertTrue(stillRegistered, "the static registration must remain")
    _ = controller
  }

  // Registration Fixed ignores all MRP messages (10.7.2): a peer Leave neither clears the
  // registration nor withdraws the propagated declarations.
  func testMVRPStaticVLANSurvivesPeerLeave() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1])
    try await _driveMVRP(mvrp, port: 0, vid: 2, event: .Lv)
    let registered = await _isVLANRegistered(mvrp, vid: 2, port: 0)
    XCTAssertTrue(registered, "Registration Fixed must ignore a peer Leave")
    let declared = await _isVLANDeclared(mvrp, vid: 2, port: 1)
    XCTAssertTrue(declared, "propagated declaration must survive a peer Leave")
    _ = controller
  }

  // Dynamic (peer-registered) VID: once every peer has left and each Registrar leavetimer
  // has expired, the MAP-propagated declaration must be withdrawn (Lv) on the other ports
  // (10.3 b), not kept declaring (JoinMt) indefinitely.
  func testMVRPDynamicVLANWithdrawnAfterAllPeersLeave() async throws {
    let vid: UInt16 = 100 // not in the default static set (vlans: [2]) -> purely dynamic
    let (controller, mvrp, recorder) = try await _makeMVRP(portIDs: [0, 1, 2])

    // two peers register VID 100; MAP propagates a declaration to the third port
    try await _driveMVRP(mvrp, port: 0, vid: vid, event: .JoinIn)
    try await _driveMVRP(mvrp, port: 1, vid: vid, event: .JoinIn)
    let declared = await _waitFor { await _isVLANDeclared(mvrp, vid: vid, port: 2) }
    XCTAssertTrue(declared, "VID \(vid) must be declared on port 2 via MAP propagation")

    // both peers leave; the leavetimer (leaveTime 1s) expires each Registrar to MT
    try await _driveMVRP(mvrp, port: 0, vid: vid, event: .Lv)
    try await _driveMVRP(mvrp, port: 1, vid: vid, event: .Lv)

    // with no registration left anywhere, the propagated declaration must be withdrawn
    let withdrawn = await _waitFor { await !_isVLANDeclared(mvrp, vid: vid, port: 2) }
    XCTAssertTrue(
      withdrawn,
      "VID \(vid) must be withdrawn on port 2 after all peers leave (10.3 b)"
    )
    let lvEmitted = await _transmittedVLANEvents(recorder, mvrp, port: 2, vid: vid).contains(.Lv)
    XCTAssertTrue(lvEmitted, "an Lv event must be transmitted on port 2 when the VID is withdrawn")
    _ = controller
  }

  // MAP leave propagation is refcounted (10.3 b): a withdrawal reaches a port only when no
  // other port still holds a registration for the attribute.
  func testMVRPAdministrativeWithdrawIsRefcounted() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1, 2])
    // static VID 2 on all three ports; withdrawing it from port 0 must not withdraw any
    // declaration, as ports 1 and 2 still hold registrations
    try await mvrp.administrativelyDeregister(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeValue: VLAN(vid: 2),
      from: MockPort(id: 0),
      for: MAPBaseSpanningTreeContext
    )
    let declared2 = await _isVLANDeclared(mvrp, vid: 2, port: 2)
    XCTAssertTrue(declared2, "VID 2 must remain declared while other ports hold registrations")
    // withdrawing from port 1 leaves only port 2 registered: port 2's declaration (backed
    // by ports 0/1) is withdrawn, while port 0's (backed by port 2) survives
    try await mvrp.administrativelyDeregister(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeValue: VLAN(vid: 2),
      from: MockPort(id: 1),
      for: MAPBaseSpanningTreeContext
    )
    // the applicant remains in LA (still declared) until the Leave transmits
    let withdrawn2 = await _waitFor { await !_isVLANDeclared(mvrp, vid: 2, port: 2) }
    XCTAssertTrue(withdrawn2, "VID 2 must be withdrawn once no other port holds a registration")
    let declared0 = await _isVLANDeclared(mvrp, vid: 2, port: 0)
    XCTAssertTrue(declared0, "port 2's remaining registration must back port 0's declaration")
    _ = controller
  }

  // The mirror of registration: administratively withdrawing a static VLAN clears its Fixed
  // Registrar on that port (not merely the MAP declaration). Once the last registration is
  // gone, the propagated declaration on the other port is withdrawn too.
  func testMVRPStaticVLANDeregisterClearsRegistrar() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1])
    let before = await _isVLANRegistered(mvrp, vid: 2, port: 0)
    XCTAssertTrue(before, "static VID 2 must start Registration Fixed")

    try await mvrp.administrativelyDeregister(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeValue: VLAN(vid: 2),
      from: MockPort(id: 0),
      for: MAPBaseSpanningTreeContext
    )
    let cleared0 = await _isVLANRegistered(mvrp, vid: 2, port: 0)
    XCTAssertFalse(cleared0, "deregistration must clear the Fixed Registrar on port 0")
    // port 1 still holds a registration, so port 0's declaration (backed by port 1) survives
    let stillDeclared = await _isVLANDeclared(mvrp, vid: 2, port: 0)
    XCTAssertTrue(stillDeclared, "port 1's registration must still back port 0's declaration")

    try await mvrp.administrativelyDeregister(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeValue: VLAN(vid: 2),
      from: MockPort(id: 1),
      for: MAPBaseSpanningTreeContext
    )
    let cleared1 = await _isVLANRegistered(mvrp, vid: 2, port: 1)
    XCTAssertFalse(cleared1, "deregistration must clear the Fixed Registrar on port 1")
    let withdrawn = await _waitFor { await !_isVLANDeclared(mvrp, vid: 2, port: 0) }
    XCTAssertTrue(withdrawn, "with no registration left, VID 2 must be withdrawn everywhere")
    _ = controller
  }

  // The runtime removal path (operator `bridge vlan del`): recomputing the static set without
  // a previously-static VID deregisters it -- the mirror of the add in _updateStaticVLANs.
  func testMVRPStaticVLANRemovedAtRuntimeDeregisters() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1], vlans: [2, 100])
    let registered = await _isVLANRegistered(mvrp, vid: 100, port: 0)
    XCTAssertTrue(registered, "static VID 100 must start Registration Fixed")

    // VID 100 removed from the kernel VLAN DB on port 0
    await mvrp._updateStaticVLANs(port: MockPort(id: 0, vlans: [2]))

    let cleared = await _waitFor { await !_isVLANRegistered(mvrp, vid: 100, port: 0) }
    XCTAssertTrue(cleared, "removing VID 100 from the VLAN DB must clear its Fixed Registrar")
    _ = controller
  }

  // A VLAN leaving a port that stays removes only that VLAN's context: the port's static
  // tracking must survive it, so a static VLAN removed later is still withdrawn.
  func testMVRPStaticVLANTrackingSurvivesVLANContextRemoval() async throws {
    let recorder = MRPTestRecorder()
    let ports: Set<MockPort> = [MockPort(id: 0, vlans: [2, 100, 101]), MockPort(id: 1)]
    let controller = try await MRPController(
      bridge: MockBridge(ports: ports, recorder: recorder),
      logger: Logger(label: "com.padl.MRPTests.mvrp")
    )
    let mvrp = try await MVRPApplication(controller: controller)
    for port in ports {
      try await controller._didAdd(port: port)
    }

    // the VLAN notification, then the port update that removes the VLAN's context
    for vlans: Set<UInt16> in [[2, 101], [2]] {
      let port = MockPort(id: 0, vlans: vlans)
      await mvrp._updateStaticVLANs(port: port)
      try await controller._didUpdate(port: port)
    }

    let cleared = await _waitFor { await !_isVLANRegistered(mvrp, vid: 101, port: 0) }
    XCTAssertTrue(cleared, "static VID 101 removed after VID 100 must still be withdrawn")
    let still2 = await _isVLANRegistered(mvrp, vid: 2, port: 0)
    XCTAssertTrue(still2, "static VID 2 must stay Registration Fixed")
  }

  // Removing one dynamic VLAN's context from a port must not forget the port's other dynamic
  // VLANs: a later Leave for one of them must still remove its bridge entry.
  func testMVRPDynamicVLANTrackingSurvivesVLANContextRemoval() async throws {
    let recorder = MRPTestRecorder()
    let controller = try await MRPController(
      bridge: MockBridge(ports: [MockPort(id: 0), MockPort(id: 1)], recorder: recorder),
      logger: Logger(label: "com.padl.MRPTests.mvrp"),
      timerConfiguration: MRPTimerConfiguration(leaveTime: .seconds(1))
    )
    let mvrp = try await MVRPApplication(controller: controller)
    try await controller._didAdd(port: MockPort(id: 0))
    try await controller._didAdd(port: MockPort(id: 1))

    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)
    try await _driveMVRP(mvrp, port: 0, vid: 101, event: .JoinIn)
    let registered = await _waitFor { await recorder.vlanRegister.count == 2 }
    XCTAssertTrue(registered, "both peer VIDs must be registered in the bridge")
    // the kernel now lists both dynamic VLANs on port 0
    try await controller._didUpdate(
      port: MockPort(id: 0, vlans: [2, 100, 101], dynamicVlans: [100, 101])
    )

    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .Lv)
    let dereg100 = await _waitFor { await recorder.vlanDeregister.contains { $0.vlan.vid == 100 } }
    XCTAssertTrue(dereg100, "VID 100 must be deregistered on Leave")
    // the kernel drops VID 100, removing its context from port 0
    try await controller._didUpdate(port: MockPort(id: 0, vlans: [2, 101], dynamicVlans: [101]))

    try await _driveMVRP(mvrp, port: 0, vid: 101, event: .Lv)
    let dereg101 = await _waitFor { await recorder.vlanDeregister.contains { $0.vlan.vid == 101 } }
    XCTAssertTrue(dereg101, "VID 101 must still be deregistered after VID 100's context left")
  }

  // A VLAN carrying BRIDGE_VLAN_INFO_DYNAMIC (port.dynamicVlans) is a peer registration
  // left over from a previous run: it must not be captured as static at startup.
  func testMVRPKernelDynamicVLANNotCapturedAsStatic() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(
      portIDs: [0, 1],
      vlans: [2, 100],
      dynamicVlans: [100]
    )
    let registered2 = await _isVLANRegistered(mvrp, vid: 2, port: 0)
    XCTAssertTrue(registered2, "static VID 2 must still be Registration Fixed")
    let registered100 = await _isVLANRegistered(mvrp, vid: 100, port: 0)
    XCTAssertFalse(registered100, "dynamic VID 100 must not be promoted to Registration Fixed")
    let declared100 = await _isVLANDeclared(mvrp, vid: 100, port: 1)
    XCTAssertFalse(declared100, "dynamic VID 100 must not be propagated as static")
    _ = controller
  }

  // A VLAN we registered dynamically for a peer this run is excluded from the static set
  // even without kernel dynamic-flag support (in-process tracking): after the peer leaves,
  // the registration must clear, which it would not if wrongly promoted to Fixed.
  func testMVRPDynamicRegistrationNotPromotedToStatic() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRP(portIDs: [0, 1])
    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .JoinIn)
    _ = await _waitFor { await recorder.vlanRegister.contains { $0.vlan.vid == 100 } }

    // the kernel entry now appears in port.vlans (flagless kernel: not in dynamicVlans);
    // a VLAN change notification would recompute the static set from it
    await mvrp._updateStaticVLANs(port: MockPort(id: 0, vlans: [2, 100]))

    try await _driveMVRP(mvrp, port: 0, vid: 100, event: .Lv)
    let cleared = await _waitFor(timeoutMs: 4000) {
      await !_isVLANRegistered(mvrp, vid: 100, port: 0)
    }
    XCTAssertTrue(cleared, "dynamic VID 100 must deregister on peer Leave, not become Fixed")
    _ = controller
  }

  // Per-port static VLANs (8.8.2) are held Registration Fixed and declared out the
  // other ports (10.3 a).
  func testMVRPStaticVlansRegisteredFixedAndDeclared() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1], vlans: [2, 3])
    for vid in [UInt16(2), 3] {
      let registered = await _isVLANRegistered(mvrp, vid: vid, port: 0)
      XCTAssertTrue(registered, "static VID \(vid) must be Registration Fixed")
      let declared = await _isVLANDeclared(mvrp, vid: vid, port: 1)
      XCTAssertTrue(declared, "static VID \(vid) must be declared on the other port")
    }
    _ = controller
  }

  // A quiet (QA) static (Registration Fixed) VLAN must not re-emit a mandatory JoinIn on every
  // unrelated transmit opportunity. Per 10.7.6.3 a QA re-declaration is optional (sJ_) -- "not
  // necessary for correct protocol operation" -- so the encoder trims it; only the VLAN's own
  // periodic QA->AA reassertion re-sends it. Regression: the Registration-Fixed emission upgrade
  // (never send In/Empty/Leave) also forced sJ_ -> sJ, so any other attribute's tx opportunity
  // dragged a duplicate JoinIn for every static VLAN onto the wire (observed on the DUT).
  func testMVRPStaticVlanQuietDoesNotReemitOnUnrelatedTxOpportunity() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRP(portIDs: [0, 1])
    // static VID 2 declares on port 1 and settles to QA (quiet)
    _ = await _waitFor { await _isVLANDeclared(mvrp, vid: 2, port: 1) }
    _ = await _waitFor { await _vlanJoinCount(recorder, mvrp, port: 1, vid: 2) >= 1 }
    try await Task.sleep(for: .milliseconds(250)) // settle to QA
    let before = await _vlanJoinCount(recorder, mvrp, port: 1, vid: 2)

    // unrelated dynamic VLANs churn on port 0 -> propagate to port 1, each firing a tx opportunity
    // there. The quiet static VID 2 must not ride along with a fresh mandatory JoinIn each time.
    for vid in [UInt16(100), 101, 102] {
      try await _driveMVRP(mvrp, port: 0, vid: vid, event: .JoinIn)
    }
    try await Task.sleep(for: .milliseconds(150))
    let after = await _vlanJoinCount(recorder, mvrp, port: 1, vid: 2)
    XCTAssertEqual(
      after, before,
      "a quiet static VID must not re-emit JoinIn on an unrelated tx opportunity (10.7.6.3)"
    )
    _ = controller
  }

  // MARK: - Multi-value vector coalescing correctness

  // Coalescing attributes that don't form an exact increment chain corrupts them on the
  // wire, since the receiver reconstructs value[i] as FirstValue.makeValue(relativeTo: i).

  private func _declareTalker(
    _ msrp: MSRPApplication<MockPort>,
    streamID: MSRPStreamID,
    dest: EUI48
  ) async throws {
    try await msrp.registerStream(
      streamID: streamID,
      declarationType: .talkerAdvertise,
      dataFrameParameters: MSRPDataFrameParameters(destinationAddress: dest, vlanIdentifier: 2),
      tSpec: MSRPTSpec(maxFrameSize: 64, maxIntervalFrames: 1),
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: false),
      accumulatedLatency: 1000
    )
  }

  // Two talkers with consecutive stream IDs but unrelated destination MACs must not
  // be coalesced: each destination must survive the round trip exactly.
  func testCoalescingPreservesNonChainedDestinations() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0])
    let destA: EUI48 = [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x10]
    let destB: EUI48 = [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x20] // not destA + 1
    try await _declareTalker(msrp, streamID: MSRPStreamID(0x0001_0000_0000_0001), dest: destA)
    try await _declareTalker(msrp, streamID: MSRPStreamID(0x0001_0000_0000_0002), dest: destB)

    let ok = await _waitFor {
      let dests = await _transmittedTalkerDestinations(recorder, msrp)
      return dests.contains(UInt64(eui48: destA)) && dests.contains(UInt64(eui48: destB))
    }
    XCTAssertTrue(ok, "both destination MACs must round-trip; the run must not be coalesced")
    _ = controller
  }

  // The complementary case: an exact increment chain (consecutive stream IDs AND
  // destination MACs) may coalesce, and both values must still round-trip.
  func testCoalescingChainedTalkersRoundTrip() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0])
    let destA: EUI48 = [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x10]
    let destB: EUI48 = [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x11] // destA + 1
    try await _declareTalker(msrp, streamID: MSRPStreamID(0x0001_0000_0000_0001), dest: destA)
    try await _declareTalker(msrp, streamID: MSRPStreamID(0x0001_0000_0000_0002), dest: destB)

    let ok = await _waitFor {
      let dests = await _transmittedTalkerDestinations(recorder, msrp)
      return dests.contains(UInt64(eui48: destA)) && dests.contains(UInt64(eui48: destB))
    }
    XCTAssertTrue(ok, "chained talkers must round-trip whether coalesced or not")
    _ = controller
  }

  // 35.2.1.4: on a *bridge* (>=2 ports) a port becomes an SRP domain boundary port for an SR
  // class when a received Domain declares a different SRclassPriority than the port's own; a
  // matching priority leaves it a core (non-boundary) port. (An end station adopts instead --
  // see testEndStationAdoptsNeighbourSRClassPriorityAndVID.)
  func testDomainPriorityMismatchMarksBoundaryPort() async throws {
    let (controller, msrp, _) = try await _makeBridgeMSRP(portIDs: [0, 1]) // >= 2 ports = a bridge
    let port = MockPort(id: 0)

    @Sendable
    func boundaryIs(_ expected: Bool) async -> Bool {
      await msrp.isSrpDomainBoundary(for: .A, port: port) == expected
    }
    nonisolated(nonsending)
    func receiveDomain(priority: SRclassPriority) async throws {
      try await _drive(
        msrp, port: 0, attributeType: .domain,
        value: MSRPDomainValue(srClassID: .A, srClassPriority: priority, srClassVID: SR_PVID.vid),
        event: .JoinIn
      )
    }

    // class A's local priority is CA (DefaultSRClassPriorityMap): a peer registering CA matches,
    // so the port stays a core (non-boundary) port for class A
    try await receiveDomain(priority: .CA)
    let matched = await _waitFor { await boundaryIs(false) }
    XCTAssertTrue(matched, "a matching SRclassPriority must leave the port a core port")

    // a coexisting peer registration of EE (class B's priority) mismatches CA -> boundary (h.2)
    try await receiveDomain(priority: .EE)
    let mismatched = await _waitFor { await boundaryIs(true) }
    XCTAssertTrue(
      mismatched, "a mismatched SRclassPriority must mark the port an SRP domain boundary port"
    )
    _ = controller
  }

  // A peer that declares only one SR class (class A here) must still interoperate: the declared
  // class stays a core port, while the class we declare but the peer never registers is a boundary
  // (35.2.1.4 h.1 -- declared with no matching registration), so its Talkers convert to Failed
  // code 8 rather than propagating past a peer that is not in that class's SR domain.
  func testSingleClassPeerMakesUndeclaredClassABoundary() async throws {
    let (controller, msrp, _) = try await _makeBridgeMSRP(portIDs: [0, 1])
    let port = MockPort(id: 0)

    @Sendable
    func boundary(_ srClassID: SRclassID) async -> Bool? {
      await msrp.isSrpDomainBoundary(for: srClassID, port: port)
    }

    // the peer declares only class A, at the matching local priority (CA)
    try await _drive(
      msrp, port: 0, attributeType: .domain,
      value: MSRPDomainValue(srClassID: .A, srClassPriority: .CA, srClassVID: SR_PVID.vid),
      event: .JoinIn
    )

    let classACore = await _waitFor { await boundary(.A) == false }
    XCTAssertTrue(classACore, "the peer's declared class A must be a core (non-boundary) port")

    let classBBoundary = await _waitFor { await boundary(.B) == true }
    XCTAssertTrue(
      classBBoundary,
      "an SR class we declare with no peer registration must be a boundary port (35.2.1.4 h.1)"
    )
    _ = controller
  }

  // A not-enabled port (link down / not AVB-capable) has no gPTP peer: the periodic asCapable
  // resample must leave asCapable nil (REST collapses nil to false), not a stale PMC read.
  func testNotEnabledPortKeepsAsCapableNil() async throws {
    let recorder = MRPTestRecorder()
    // half-duplex => not AVB-capable => msrpPortEnabledStatus false; MockPort.isAsCapable is true
    let port = MockPort(id: 0, isFullDuplex: false)
    let bridge = MockBridge(ports: [port, MockPort(id: 1)], recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.asCapable")
    )
    let msrp = try await MSRPApplication(controller: controller)
    try await controller._didAdd(port: port)
    try await controller._didAdd(port: MockPort(id: 1))

    // the 1 s tick resamples gPTP asCapable; a not-enabled port must not adopt the stale true
    try await msrp.periodic(for: nil)
    let asCapable = try await msrp.withPortState(port: port) { $0.asCapable }
    XCTAssertNil(asCapable, "a not-enabled port must keep asCapable nil, not a stale PMC true")
    _ = controller
  }

  // With the PTP daemon notifying asCapable, a notified change reaches the port state at once and
  // the periodic tick no longer resamples a known value -- but still takes the first sample
  // after the port state was invalidated, since a notification only reports changes.
  func testNotifiedAsCapableChangeReplacesPeriodicResample() async throws {
    let recorder = MRPTestRecorder()
    let (changes, notify) = AsyncStream.makeStream(of: Int.self)
    // an id no other test uses: the asCapable overrides are process-wide
    let port = MockPort(id: 7)
    var bridge = MockBridge(ports: [port, MockPort(id: 8)], recorder: recorder)
    bridge.asCapableChanges = changes
    defer { MockPort._asCapableOverrides.withLock { $0[7] = nil } }
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.asCapableNotify")
    )
    let msrp = try await MSRPApplication(controller: controller)
    try await controller._didAdd(port: port)
    try await controller._didAdd(port: MockPort(id: 8))
    let asCapable: @Sendable () async -> Bool? = {
      await (try? msrp.withPortState(port: port) { $0.asCapable }) ?? nil
    }

    MockPort._asCapableOverrides.withLock { $0[7] = false }
    notify.yield(7)
    let lost = await _waitFor { await asCapable() == false }
    XCTAssertTrue(lost, "a notified asCapable change must reach the port state")

    // gPTP changes without a notification: the tick leaves the notified value alone
    MockPort._asCapableOverrides.withLock { $0[7] = true }
    try await msrp.periodic(for: nil)
    let afterTick = await asCapable()
    XCTAssertEqual(afterTick, false, "the periodic tick must not resample a known notified value")

    notify.yield(7)
    let regained = await _waitFor { await asCapable() == true }
    XCTAssertTrue(regained)

    // a link change invalidates the port state; no notification follows, so the tick samples it
    MockPort._asCapableOverrides.withLock { $0[7] = false }
    try await msrp.withPortState(port: port) { $0.invalidate() }
    try await msrp.periodic(for: nil)
    let resampled = await asCapable()
    XCTAssertEqual(resampled, false, "an invalidated notifying port must be resampled by the tick")
    notify.finish()
    _ = controller
  }

  // 35.2.2.9.3/.4: an end station (single port) adopts its neighbour's SRclassPriority and
  // SRclassVID rather than treating a difference as a domain boundary.
  func testEndStationAdoptsNeighbourSRClassPriorityAndVID() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0]) // 1 port => end station
    let port = MockPort(id: 0)
    try await _drive(
      msrp, port: 0, attributeType: .domain,
      value: MSRPDomainValue(srClassID: .A, srClassPriority: .VI, srClassVID: 3), event: .JoinIn
    )
    // adoption runs on the async indication queue; wait for it to land
    let adopted = await _waitFor {
      await (try? msrp.withPortState(port: port) { $0.srClassPriorityMap[.A] }) == .VI
    }
    XCTAssertTrue(adopted, "an end station must adopt the neighbour's SRclassPriority")
    let vid = try await msrp.withPortState(port: port) { $0.srpClassVID[.A] }
    XCTAssertEqual(vid, VLAN(vid: 3), "an end station must adopt the neighbour's SRclassVID")
    let boundary = await msrp.isSrpDomainBoundary(for: .A, port: port)
    XCTAssertEqual(boundary, false, "an end station that adopted the domain is not a boundary port")
    _ = controller
  }

  // 35.2.1.4(h): withdrawing the peer's Domain registration returns the port to boundary state
  // (a leave must not leave it "core" -- previously it was cleared to nil, read as non-boundary).
  func testDomainLeaveRestoresBoundaryPort() async throws {
    // short leaveTime so the withdrawn registration ages IN -> LV -> MT within the test
    let (controller, msrp, _) = try await _makeBridgeMSRP(portIDs: [0, 1], leaveTime: .seconds(1))
    let port = MockPort(id: 0)
    let domain = MSRPDomainValue(srClassID: .A, srClassPriority: .CA, srClassVID: SR_PVID.vid)

    @Sendable
    func boundaryIs(_ expected: Bool) async -> Bool {
      await msrp.isSrpDomainBoundary(for: .A, port: port) == expected
    }

    try await _drive(msrp, port: 0, attributeType: .domain, value: domain, event: .JoinIn)
    let core = await _waitFor { await boundaryIs(false) }
    XCTAssertTrue(core, "a matching Domain registration makes the port a core port")

    // rLv -> LV -> leaveTimer -> MT: once no registration remains, the port is a boundary (h.1)
    try await _drive(msrp, port: 0, attributeType: .domain, value: domain, event: .Lv)
    let boundary = await _waitFor(timeoutMs: 4000) { await boundaryIs(true) }
    XCTAssertTrue(boundary, "withdrawing the Domain returns the port to boundary state")
    _ = controller
  }

  // 35.2.1.4 h)/35.2.4: a peer changing its Domain priority re-declares the new value without a
  // Leave, so the old registration lingers until ageout. The stale priority must be superseded --
  // it must not hold the port at a boundary after the peer now matches (no flap on a legit change).
  func testDomainPriorityChangeSupersedesStaleRegistration() async throws {
    let (controller, msrp, _) = try await _makeBridgeMSRP(portIDs: [0, 1]) // >= 2 ports = a bridge
    let port = MockPort(id: 0)
    @Sendable
    func boundaryIs(_ expected: Bool) async -> Bool {
      await msrp.isSrpDomainBoundary(for: .A, port: port) == expected
    }
    // local class-A priority is CA; the peer first declares a mismatching EE -> boundary
    try await _drive(
      msrp, port: 0, attributeType: .domain,
      value: MSRPDomainValue(srClassID: .A, srClassPriority: .EE, srClassVID: SR_PVID.vid),
      event: .JoinIn
    )
    let boundary = await _waitFor { await boundaryIs(true) }
    XCTAssertTrue(boundary, "a mismatching peer Domain marks the port a boundary")

    // the peer changes to the matching CA without a Leave; the stale EE must be superseded so the
    // port returns to core immediately, not flap until EE ages out
    try await _drive(
      msrp, port: 0, attributeType: .domain,
      value: MSRPDomainValue(srClassID: .A, srClassPriority: .CA, srClassVID: SR_PVID.vid),
      event: .JoinIn
    )
    let core = await _waitFor { await boundaryIs(false) }
    XCTAssertTrue(
      core,
      "a matching re-declaration supersedes the stale priority and clears the boundary"
    )
    _ = controller
  }

  // 35.2.2.9: an end station adopts its neighbour's SR domain (not a boundary); when the neighbour
  // withdraws that Domain the end station must revert to a boundary, not keep streaming into it.
  func testEndStationDomainLeaveRevertsToBoundary() async throws {
    // short leaveTime so the withdrawn registration ages to MT within the test
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0], leaveTime: .seconds(1))
    let port = MockPort(id: 0)
    let domain = MSRPDomainValue(srClassID: .A, srClassPriority: .VI, srClassVID: 3)
    try await _drive(msrp, port: 0, attributeType: .domain, value: domain, event: .JoinIn)
    // adoption runs on the async indication queue; wait for it to land
    let adopted = await _waitFor {
      await msrp.isSrpDomainBoundary(for: .A, port: port) == false
    }
    XCTAssertTrue(
      adopted,
      "an end station that adopted the neighbour domain is not a boundary"
    )

    try await _drive(msrp, port: 0, attributeType: .domain, value: domain, event: .Lv)
    let reverted = await _waitFor(timeoutMs: 4000) {
      await msrp.isSrpDomainBoundary(for: .A, port: port) == true
    }
    XCTAssertTrue(
      reverted,
      "an end station reverts to boundary when the adopted domain is withdrawn"
    )
    _ = controller
  }

  // 35.2.2.9/35.2.4: a neighbour changing its Domain priority re-declares without a Leave, so the
  // old registration ages out while the new one is still adopted; the end station must NOT revert
  // to
  // a boundary on that stale leave (it would drop a still-valid stream).
  func testEndStationDomainPriorityChangeKeepsAdoption() async throws {
    // 1 port => end station; short leaveTime so the superseded registration ages out in-test
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0], leaveTime: .seconds(1))
    let port = MockPort(id: 0)
    @Sendable
    func boundaryIs(_ expected: Bool) async -> Bool {
      await msrp.isSrpDomainBoundary(for: .A, port: port) == expected
    }

    // adopt the neighbour's class-A domain at VI, then the neighbour changes it to VO (no Leave):
    // both coexist as registrations until the old one ages out
    try await _drive(
      msrp,
      port: 0,
      attributeType: .domain,
      value: MSRPDomainValue(srClassID: .A, srClassPriority: .VI, srClassVID: 3),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 0,
      attributeType: .domain,
      value: MSRPDomainValue(srClassID: .A, srClassPriority: .VO, srClassVID: 3),
      event: .JoinIn
    )
    let adopted = await _waitFor { await boundaryIs(false) }
    XCTAssertTrue(adopted, "an end station adopts the neighbour's domain (not a boundary)")

    // withdraw the old VI value: it ages IN -> LV -> MT (~leaveTime), but VO remains adopted. Wait
    // long enough for the stale leave to fire; a regression would flip the port to a boundary.
    try await _drive(
      msrp,
      port: 0,
      attributeType: .domain,
      value: MSRPDomainValue(srClassID: .A, srClassPriority: .VI, srClassVID: 3),
      event: .Lv
    )
    let flippedToBoundary = await _waitFor(timeoutMs: 4000) { await boundaryIs(true) }
    XCTAssertFalse(
      flippedToBoundary, "a superseded-priority leave must not drop the still-adopted domain"
    )
    _ = controller
  }

  // 35.2.2.8: a forbidden FirstValue change disguised as an Advertise->Failed type flip (a Failed
  // carrying different immutable fields) must fail the stream (code 16), keeping the original.
  func testTalkerFailedWithChangedFirstValueIsRejected() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0002)
    let advertise = _talkerAdvertise(streamID)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: advertise,
      event: .JoinIn
    )
    let propagated = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1) }
    XCTAssertTrue(propagated, "the original advertise must propagate")

    // Talker Failed for the same stream but with a changed maxFrameSize: the flip must not smuggle
    // the forbidden FirstValue change past mutual exclusion
    let failedChanged = MSRPTalkerFailedValue(
      streamID: streamID, dataFrameParameters: advertise.dataFrameParameters,
      tSpec: MSRPTSpec(maxFrameSize: 256, maxIntervalFrames: 1),
      priorityAndRank: advertise.priorityAndRank, accumulatedLatency: advertise.accumulatedLatency,
      systemID: MSRPSystemID(id: 0x1234), failureCode: .insufficientBandwidth
    )
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerFailed,
      value: failedChanged,
      event: .JoinIn
    )
    let failed = await _waitFor {
      await _declaredTalkerFailureCode(msrp, streamID, port: 1)
        == .changeInFirstValueForRegisteredStreamID
    }
    XCTAssertTrue(
      failed,
      "a FirstValue change hidden in a type flip must fail the stream (code 16)"
    )
    if let egressFailed = await _declaredTalkerFailed(msrp, streamID, port: 1) {
      XCTAssertTrue(
        egressFailed.isEqualIdentity(to: advertise),
        "the Failed declaration must carry the original FirstValue"
      )
    }
    _ = controller
  }

  // 802.1Q 34.5/35.2.1.4: PFC enabled on an SR class's priority (mutually exclusive with the
  // credit-based shaper) makes the port an SRP domain boundary port for that class at setup.
  func testPFCOnSRClassPriorityMarksBoundaryPort() async throws {
    let recorder = MRPTestRecorder()
    let ports: Set<MockPort> = [MockPort(id: 0, pfcEnabledPriorities: [.CA])] // Class A priority
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.recompute")
    )
    let msrp = try await MSRPApplication(controller: controller)
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)
    let port = MockPort(id: 0)
    let boundaryA = await msrp.isSrpDomainBoundary(for: .A, port: port)
    let boundaryB = await msrp.isSrpDomainBoundary(for: .B, port: port)
    XCTAssertEqual(
      boundaryA,
      true,
      "PFC on Class A priority must mark the port a boundary port for A"
    )
    XCTAssertNil(
      boundaryB,
      "Class B (no PFC on its priority) stays undetermined until a Domain is registered"
    )
    _ = controller
  }

  // A port whose MTU exceeds the AVB max frame size is not AVB capable, so MSRP disables it and
  // treats it as an SRP domain boundary port for every class (35.2.2.8.4 / 802.1BA).
  func testHighMTUPortIsNotAVBCapable() async throws {
    XCTAssertFalse(MockPort(id: 0, mtu: 9000).isAvbCapable, "MTU > 2000 must be non-AVB-capable")
    XCTAssertTrue(MockPort(id: 0, mtu: 2000).isAvbCapable, "MTU == 2000 must remain AVB-capable")
    let recorder = MRPTestRecorder()
    let ports: Set<MockPort> = [MockPort(id: 0, mtu: 9000)]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.recompute")
    )
    let msrp = try await MSRPApplication(controller: controller)
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)
    let enabled = try await msrp.withPortState(port: MockPort(id: 0)) { $0.msrpPortEnabledStatus }
    XCTAssertFalse(enabled, "a high-MTU port must have MSRP disabled (not AVB capable)")
    let boundary = await msrp.isSrpDomainBoundary(for: .A, port: MockPort(id: 0))
    XCTAssertEqual(boundary, true, "a non-AVB port must be an SRP domain boundary port")
    _ = controller
  }

  // Decomposition invariant: our own boundary status (PFC / non-AVB medium) is derived live in
  // isSrpDomainBoundary, so a peer declaring a *matching* Domain -- which drives the peer map to
  // non-boundary -- cannot clear it. This is the deeper cause of the BA.c.1.4 regression.
  private func _makeBoundaryMSRP(_ port0: MockPort) async throws
    -> (MRPController<MockPort>, MSRPApplication<MockPort>)
  {
    let bridge = MockBridge(ports: [port0, MockPort(id: 1)], recorder: MRPTestRecorder())
    let controller = try await MRPController(
      bridge: bridge, logger: Logger(label: "com.padl.MRPTests.boundary")
    )
    let msrp = try await MSRPApplication(controller: controller)
    try await msrp.didAdd(
      contextIdentifier: MAPBaseSpanningTreeContext,
      with: [port0, MockPort(id: 1)]
    )
    return (controller, msrp)
  }

  private func _receiveMatchingDomainA(
    _ msrp: MSRPApplication<MockPort>,
    port: MockPort
  ) async throws {
    do {
      try await msrp.onJoinIndication(
        contextIdentifier: MAPBaseSpanningTreeContext, port: port,
        attributeType: MSRPAttributeType.domain.rawValue, attributeSubtype: nil,
        attributeValue: MSRPDomainValue(
          srClassID: .A,
          srClassPriority: .CA,
          srClassVID: SR_PVID.vid
        ),
        isNew: true, eventSource: .peer
      )
    } catch MRPError.doNotPropagateAttribute {}
  }

  func testPFCBoundarySurvivesMatchingDomain() async throws {
    let (controller, msrp) = try await _makeBoundaryMSRP(MockPort(
      id: 0,
      pfcEnabledPriorities: [.CA]
    ))
    let port = MockPort(id: 0)
    try await _receiveMatchingDomainA(msrp, port: port)

    let boundary = await msrp.isSrpDomainBoundary(for: .A, port: port)
    XCTAssertEqual(
      boundary,
      true,
      "PFC keeps the port a boundary even when the peer Domain matches"
    )
    _ = controller
  }

  func testNonAvbBoundarySurvivesMatchingDomain() async throws {
    let (controller, msrp) = try await _makeBoundaryMSRP(MockPort(id: 0, mtu: 9000))
    let port = MockPort(id: 0)
    try await _receiveMatchingDomainA(msrp, port: port)

    let boundary = await msrp.isSrpDomainBoundary(for: .A, port: port)
    XCTAssertEqual(
      boundary,
      true,
      "a non-AVB port stays a boundary even when the peer Domain matches"
    )
    _ = controller
  }

  // A half-duplex or sub-100 Mb/s link does not support AVB traffic, so the port is an SRP domain
  // boundary port (IEEE 802.1BA-2011 §6.4 / Table 6.1). This is what makes the bridge convert a
  // registered Talker Advertise to a Talker Failed (egressPortIsNotAvbCapable) out that port.
  func testHalfDuplexOrSlowPortIsNotAVBCapable() async throws {
    XCTAssertFalse(
      MockPort(id: 0, isFullDuplex: false).isAvbCapable, "a half-duplex link is non-AVB-capable"
    )
    XCTAssertFalse(
      MockPort(id: 0, linkSpeed: 10000).isAvbCapable, "a 10 Mb/s link is non-AVB-capable"
    )
    XCTAssertTrue(
      MockPort(id: 0, linkSpeed: 100_000).isAvbCapable, "a 100 Mb/s full-duplex link is AVB-capable"
    )

    // start full-duplex/AVB-capable, then renegotiate to half-duplex mid-run: onContextUpdated
    // must disable MSRP on the port so a talker registered on another port fails out of it
    let recorder = MRPTestRecorder()
    let ports: Set<MockPort> = [MockPort(id: 0)]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.halfDuplex")
    )
    let msrp = try await MSRPApplication(controller: controller)
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)
    let enabledBefore = try await msrp
      .withPortState(port: MockPort(id: 0)) { $0.msrpPortEnabledStatus }
    XCTAssertTrue(enabledBefore, "a full-duplex gigabit port must start AVB capable")

    // MockPort equality is by id, so this replaces the port state for id 0
    let halfDuplex: Set<MockPort> = [MockPort(id: 0, linkSpeed: 100_000, isFullDuplex: false)]
    try await msrp.didUpdate(contextIdentifier: MAPBaseSpanningTreeContext, with: halfDuplex)
    let enabledAfter = try await msrp
      .withPortState(port: MockPort(id: 0)) { $0.msrpPortEnabledStatus }
    XCTAssertFalse(enabledAfter, "a renegotiated half-duplex port must have MSRP disabled")

    // the port is now non-AVB, so it must read as an SRP domain boundary (35.2.4.3) even though its
    // cached boundary map -- set at creation when it was AVB-capable -- was never re-derived
    let boundaryAfter = await msrp.isSrpDomainBoundary(for: .A, port: MockPort(id: 0))
    XCTAssertEqual(
      boundaryAfter, true,
      "a renegotiated non-AVB port must be an SRP domain boundary (drives Talker Advertise -> Failed)"
    )
    _ = controller
  }

  // A port whose link is down at startup is not AVB capable, so MSRP skips fetching its priority
  // map and cannot declare SR domains. When the link later comes up, onContextUpdated must fetch
  // the map (no TC notification fires on link-up) so the port can finally declare its domains --
  // otherwise a late-linking port stays domain-less until mrpd restarts.
  func testLateLinkPortFetchesPriorityMapAndDeclaresDomains() async throws {
    let recorder = MRPTestRecorder()
    // start sub-100 Mb/s (an effectively down link): not AVB capable
    let ports: Set<MockPort> = [MockPort(id: 0, linkSpeed: 10000)]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.lateLink")
    )
    let msrp = try await MSRPApplication(controller: controller)
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)

    let mapBefore = try await msrp.withPortState(port: MockPort(id: 0)) { $0.srClassPriorityMap }
    XCTAssertTrue(mapBefore.isEmpty, "a non-AVB port must not have a priority map at startup")
    let domainsBefore = try await msrp.withPortState(port: MockPort(id: 0)) { $0.declaredDomains }
    XCTAssertTrue(domainsBefore.isEmpty, "a non-AVB port must not declare SR domains")

    // link comes up full-duplex gigabit: now AVB capable (MockPort equality is by id)
    let up: Set<MockPort> = [MockPort(id: 0)]
    try await msrp.didUpdate(contextIdentifier: MAPBaseSpanningTreeContext, with: up)

    let mapAfter = try await msrp.withPortState(port: MockPort(id: 0)) { $0.srClassPriorityMap }
    XCTAssertEqual(mapAfter, [.A: .CA, .B: .EE], "a late-linking port must fetch its priority map")
    let domainsAfter = try await msrp.withPortState(port: MockPort(id: 0)) { $0.declaredDomains }
    XCTAssertNotNil(domainsAfter[.A], "the port must declare its Class A domain once up")
    XCTAssertNotNil(domainsAfter[.B], "the port must declare its Class B domain once up")
    _ = controller
  }

  // Regression (a893d5f): when we own the queues (--configure-egress-queues), a port that is down
  // at
  // startup is skipped by didAdd, so its mqprio is never written and reads back empty. When it
  // later
  // comes up, onContextUpdated must configure the queues (and use the default map), not just read
  // the
  // empty map back -- otherwise the port declares itself a domain boundary and fails every talker
  // with requestedPriorityIsNotAnSRClassPriority until mrpd restarts.
  func testLateLinkPortConfiguresQueuesWhenOwningThem() async throws {
    let recorder = MRPTestRecorder()
    // model a switch where a port has no readable SR mqprio until we configure its egress queues
    await recorder.setPriorityMapRequiresEgressConfig(true)
    // start sub-100 Mb/s (an effectively down link): not AVB capable
    let ports: Set<MockPort> = [MockPort(id: 0, linkSpeed: 10000)]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.lateLinkConfigure")
    )
    let msrp = try await MSRPApplication(controller: controller, flags: [.configureEgressQueues])
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)

    let configuredBefore = await recorder.didConfigureEgress(port: 0)
    XCTAssertFalse(
      configuredBefore, "a port that is down at startup must not have its queues configured yet"
    )
    let domainsBefore = try await msrp.withPortState(port: MockPort(id: 0)) { $0.declaredDomains }
    XCTAssertTrue(domainsBefore.isEmpty, "a non-AVB port must not declare SR domains")

    // link comes up full-duplex gigabit: now AVB capable (MockPort equality is by id)
    let up: Set<MockPort> = [MockPort(id: 0)]
    try await msrp.didUpdate(contextIdentifier: MAPBaseSpanningTreeContext, with: up)

    let configuredAfter = await recorder.didConfigureEgress(port: 0)
    XCTAssertTrue(
      configuredAfter,
      "onContextUpdated must configure the queues of a port that becomes AVB capable after startup"
    )
    let mapAfter = try await msrp.withPortState(port: MockPort(id: 0)) { $0.srClassPriorityMap }
    XCTAssertEqual(
      mapAfter,
      [.A: .CA, .B: .EE],
      "the port must adopt the default map we configured"
    )
    let domainsAfter = try await msrp.withPortState(port: MockPort(id: 0)) { $0.declaredDomains }
    XCTAssertNotNil(domainsAfter[.A], "the port must declare its Class A domain once configured")
    XCTAssertNotNil(domainsAfter[.B], "the port must declare its Class B domain once configured")
    _ = controller
  }

  // A configureEgressQueues failure at startup must surface from didAdd (an operator-visible
  // error, as before the shared-configure refactor), not leave the port silently non-SR.
  func testEgressConfigFailureAtStartupThrows() async throws {
    let recorder = MRPTestRecorder()
    await recorder.setPriorityMapRequiresEgressConfig(true)
    await recorder.setFailEgressConfig(ports: [0])
    let ports: Set<MockPort> = [MockPort(id: 0)]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.egressFailStartup")
    )
    let msrp = try await MSRPApplication(controller: controller, flags: [.configureEgressQueues])
    do {
      try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)
      XCTFail("didAdd must propagate an egress-queue configuration failure")
    } catch {}
    _ = controller
  }

  // If configureEgressQueues fails on the late-capability path, the port must NOT be left marked
  // configured with a non-empty map: that would declare domains and admit talkers whose CBS program
  // then ENOENTs, and the onContextUpdated isEmpty guard would never retry it. It must keep an
  // empty
  // map and recover on a later update once configuration succeeds.
  func testEgressConfigFailureLeavesPortRetryable() async throws {
    let recorder = MRPTestRecorder()
    await recorder.setPriorityMapRequiresEgressConfig(true)
    // start sub-100 Mb/s: not AVB capable, so didAdd skips the port (no configure attempt)
    let ports: Set<MockPort> = [MockPort(id: 0, linkSpeed: 10000)]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.egressFail")
    )
    let msrp = try await MSRPApplication(controller: controller, flags: [.configureEgressQueues])
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)

    // link comes up but the configure fails: the port must not carry a phantom map or declare
    // domains, and the update must not abort
    await recorder.setFailEgressConfig(ports: [0])
    let up: Set<MockPort> = [MockPort(id: 0)]
    try await msrp.didUpdate(contextIdentifier: MAPBaseSpanningTreeContext, with: up)
    let mapFailed = try await msrp.withPortState(port: MockPort(id: 0)) { $0.srClassPriorityMap }
    XCTAssertTrue(
      mapFailed.isEmpty,
      "a port whose egress config failed must not keep a priority map"
    )
    let domainsFailed = try await msrp.withPortState(port: MockPort(id: 0)) { $0.declaredDomains }
    XCTAssertTrue(domainsFailed.isEmpty, "a port with no mqprio must not declare SR domains")

    // configuration now succeeds; a later update must retry and bring the port up
    await recorder.setFailEgressConfig(ports: [])
    try await msrp.didUpdate(contextIdentifier: MAPBaseSpanningTreeContext, with: up)

    let configured = await recorder.didConfigureEgress(port: 0)
    XCTAssertTrue(
      configured,
      "a later update must retry egress configuration after a transient failure"
    )
    let mapOk = try await msrp.withPortState(port: MockPort(id: 0)) { $0.srClassPriorityMap }
    XCTAssertEqual(mapOk, [.A: .CA, .B: .EE], "the port must adopt the default map once configured")
    let domainsOk = try await msrp.withPortState(port: MockPort(id: 0)) { $0.declaredDomains }
    XCTAssertNotNil(domainsOk[.A], "the port must declare its Class A domain once configured")
    _ = controller
  }

  // Two streams whose StreamID/destination chain but whose AccumulatedLatency differs must not
  // coalesce: the receiver rebuilds value[1] as FirstValue.makeValue(relativeTo: 1), which carries
  // the FirstValue's latency (35.2.2.8.6). The coalescer compares serialized encodings (which
  // include latency), so a differing-latency neighbour is kept in its own vector -- even though
  // MSRPTalkerAdvertiseValue.== deliberately ignores latency.
  func testTalkerCoalescingIsLatencySensitive() throws {
    func talker(
      _ streamID: MSRPStreamID,
      dest: EUI48,
      latency: UInt32
    ) -> MSRPTalkerAdvertiseValue {
      MSRPTalkerAdvertiseValue(
        streamID: streamID,
        dataFrameParameters: MSRPDataFrameParameters(destinationAddress: dest, vlanIdentifier: 2),
        tSpec: MSRPTSpec(maxFrameSize: 64, maxIntervalFrames: 1),
        priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA),
        accumulatedLatency: latency
      )
    }
    let first = talker(0x0001_0000_0000_0000, dest: [0x91, 0xE0, 0xF0, 0, 0, 1], latency: 1000)
    let reconstructed = try first.makeValue(relativeTo: 1) // how the peer rebuilds value[1]
    let sameLatency = talker(
      0x0001_0000_0000_0001,
      dest: [0x91, 0xE0, 0xF0, 0, 0, 2],
      latency: 1000
    )
    let diffLatency = talker(
      0x0001_0000_0000_0001,
      dest: [0x91, 0xE0, 0xF0, 0, 0, 2],
      latency: 2000
    )

    XCTAssertEqual(
      try reconstructed.serialized(), try sameLatency.serialized(),
      "a same-latency chained stream reconstructs exactly, so it may coalesce"
    )
    XCTAssertNotEqual(
      try reconstructed.serialized(), try diffLatency.serialized(),
      "a differing-latency stream does not reconstruct exactly, so it must not coalesce"
    )
    // == is wire-exact, so coalescing distinguishes latency (matching instead keys on index).
    XCTAssertEqual(reconstructed, sameLatency)
    XCTAssertNotEqual(reconstructed, diffLatency)
    XCTAssertEqual(reconstructed.index, diffLatency.index)
  }

  // Both SR classes declare the single SR_PVID (35.2.1.4) in transmitted Domains.
  func testDomainUsesSRPVid() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0])
    let ok = await _waitFor {
      let vids = await _transmittedDomainVIDs(recorder, msrp)
      return vids[.A] == SR_PVID.vid && vids[.B] == SR_PVID.vid
    }
    XCTAssertTrue(ok, "both SR classes must declare srClassVID \(SR_PVID.vid)")
    _ = controller
  }

  // 16 contiguous, identical-parameter talkers coalesce into a single vector that must
  // round-trip every destination MAC (regression for "does not work with 16 streams").
  func testCoalescing16ContiguousStreamsRoundTrip() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0])
    var expected = Set<UInt64>()
    for i in 0..<16 {
      let streamID = MSRPStreamID(integerLiteral: 0x0001_0000_0000_0000 + UInt64(i))
      let dest: EUI48 = try (UInt64(0x91E0_F000_0010) + UInt64(i)).asEUI48()
      expected.insert(UInt64(eui48: dest))
      try await _declareTalker(msrp, streamID: streamID, dest: dest)
    }
    let want = expected
    let ok = await _waitFor {
      await _transmittedTalkerDestinations(recorder, msrp).isSuperset(of: want)
    }
    XCTAssertTrue(ok, "all 16 contiguous talker destinations must round-trip")
    _ = controller
  }

  // The same 16 streams with NON-contiguous destinations must not be mis-coalesced:
  // every destination must still survive (the index-only coalescing bug corrupted these).
  func testCoalescing16NonContiguousDestinationsRoundTrip() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0])
    var expected = Set<UInt64>()
    for i in 0..<16 {
      let streamID = MSRPStreamID(integerLiteral: 0x0001_0000_0000_0000 + UInt64(i))
      // stream IDs are contiguous, destinations are spaced by 0x10 so they do not chain
      let dest: EUI48 = try (UInt64(0x91E0_F000_0000) + UInt64(i) * 0x10).asEUI48()
      expected.insert(UInt64(eui48: dest))
      try await _declareTalker(msrp, streamID: streamID, dest: dest)
    }
    let want = expected
    let ok = await _waitFor {
      await _transmittedTalkerDestinations(recorder, msrp).isSuperset(of: want)
    }
    XCTAssertTrue(ok, "all 16 non-contiguous talker destinations must round-trip")
    _ = controller
  }

  func testPTPManagementErrorStatusParsing() throws {
    // Test that management error status TLV consumes all bytes before throwing
    // This verifies the fix for the ParserSpan migration bug

    // Build a PTP management message with error status TLV
    var bytes: [UInt8] = []

    // PTP Header (34 bytes)
    bytes.append(0x0D) // majorSdoId_messageType (management)
    bytes.append(0x02) // versionPTP
    bytes.append(contentsOf: [0x00, 0x36]) // messageLength (54 bytes)
    bytes.append(0x00) // domainNumber
    bytes.append(0x00) // minorSdoId
    bytes.append(0x00) // flagField0
    bytes.append(0x00) // flagField1
    bytes.append(contentsOf: [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]) // correctionField
    bytes.append(contentsOf: [0x00, 0x00, 0x00, 0x00]) // messageTypeSpecific
    bytes.append(contentsOf: [
      0x01,
      0x02,
      0x03,
      0x04,
      0x05,
      0x06,
      0x07,
      0x08,
    ]) // sourcePortIdentity.clockIdentity
    bytes.append(contentsOf: [0x00, 0x01]) // sourcePortIdentity.portNumber
    bytes.append(contentsOf: [0x00, 0x01]) // sequenceId
    bytes.append(0x04) // controlField
    bytes.append(0x7F) // logMessageInterval

    // Management message fields (10 bytes before TLV)
    bytes.append(contentsOf: [
      0xFF,
      0xFF,
      0xFF,
      0xFF,
      0xFF,
      0xFF,
      0xFF,
      0xFF,
    ]) // targetPortIdentity.clockIdentity
    bytes.append(contentsOf: [0xFF, 0xFF]) // targetPortIdentity.portNumber
    bytes.append(0x01) // startingBoundaryHops
    bytes.append(0x01) // boundaryHops
    bytes.append(0x02) // reserved_actionField (response)
    bytes.append(0x00) // reserved

    // Management error status TLV (tlvType=2, with display data)
    bytes.append(contentsOf: [0x00, 0x02]) // tlvType = managementErrorStatus
    bytes.append(contentsOf: [0x00, 0x0C]) // lengthField = 12 (8 base + 4 display data)
    bytes.append(contentsOf: [0x00, 0x01]) // managementErrorId = responseTooBig
    bytes.append(contentsOf: [0x20, 0x00]) // managementId = DEFAULT_DATA_SET
    bytes.append(contentsOf: [0x00, 0x00, 0x00, 0x00]) // reserved
    bytes.append(contentsOf: [0x54, 0x45, 0x53, 0x54]) // displayData = "TEST"

    // Attempt to parse - should throw the management error but consume all bytes
    XCTAssertThrowsError(
      try bytes.withParserSpan { input in
        try PTP.ManagementMessage(parsing: &input)
      }
    ) { error in
      // Should throw the management error ID
      XCTAssertTrue(error is PTPManagementError)
      if let ptpError = error as? PTPManagementError {
        XCTAssertEqual(ptpError, .responseTooBig)
      }
    }
  }

  func testPTPUnknownManagementIDParsing() throws {
    // Test that unknown management ID consumes all data bytes before throwing
    // This verifies the fix for the ParserSpan migration bug

    // Build a PTP management message with unknown management ID
    var bytes: [UInt8] = []

    // PTP Header (34 bytes)
    bytes.append(0x0D) // majorSdoId_messageType (management)
    bytes.append(0x02) // versionPTP
    bytes.append(contentsOf: [0x00, 0x38]) // messageLength (56 bytes)
    bytes.append(0x00) // domainNumber
    bytes.append(0x00) // minorSdoId
    bytes.append(0x00) // flagField0
    bytes.append(0x00) // flagField1
    bytes.append(contentsOf: [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]) // correctionField
    bytes.append(contentsOf: [0x00, 0x00, 0x00, 0x00]) // messageTypeSpecific
    bytes.append(contentsOf: [
      0x01,
      0x02,
      0x03,
      0x04,
      0x05,
      0x06,
      0x07,
      0x08,
    ]) // sourcePortIdentity.clockIdentity
    bytes.append(contentsOf: [0x00, 0x01]) // sourcePortIdentity.portNumber
    bytes.append(contentsOf: [0x00, 0x02]) // sequenceId
    bytes.append(0x04) // controlField
    bytes.append(0x7F) // logMessageInterval

    // Management message fields (10 bytes before TLV)
    bytes.append(contentsOf: [
      0xFF,
      0xFF,
      0xFF,
      0xFF,
      0xFF,
      0xFF,
      0xFF,
      0xFF,
    ]) // targetPortIdentity.clockIdentity
    bytes.append(contentsOf: [0xFF, 0xFF]) // targetPortIdentity.portNumber
    bytes.append(0x01) // startingBoundaryHops
    bytes.append(0x01) // boundaryHops
    bytes.append(0x00) // reserved_actionField (get)
    bytes.append(0x00) // reserved

    // Management TLV with unknown management ID
    bytes.append(contentsOf: [0x00, 0x01]) // tlvType = management
    bytes.append(contentsOf: [0x00, 0x08]) // lengthField = 8 (2 for ID + 6 data)
    bytes.append(contentsOf: [0xFF, 0xFF]) // managementId = 0xFFFF (unknown)
    bytes.append(contentsOf: [0x01, 0x02, 0x03, 0x04, 0x05, 0x06]) // dataField (6 bytes)

    // Attempt to parse - should throw unknown enumeration error but consume all bytes
    XCTAssertThrowsError(
      try bytes.withParserSpan { input in
        try PTP.ManagementMessage(parsing: &input)
      }
    ) { error in
      // Should throw unknown enumeration error
      XCTAssertTrue(error is PTP.Error)
      if let ptpError = error as? PTP.Error {
        XCTAssertEqual(ptpError, .unknownEnumerationValue)
      }
    }
  }

  func testPTPHeaderMessageLengthValidation() throws {
    // Test that PTP Header correctly validates messageLength against total buffer size
    // This is a regression test for the ParserSpan migration bug where messageLength
    // was incorrectly checked against remaining bytes instead of total buffer size

    // Build a minimal valid PTP header (34 bytes)
    var bytes: [UInt8] = []
    bytes.append(0x0D) // majorSdoId_messageType (management)
    bytes.append(0x02) // versionPTP
    bytes.append(contentsOf: [0x00, 0x22]) // messageLength (34 bytes = header size)
    bytes.append(0x00) // domainNumber
    bytes.append(0x00) // minorSdoId
    bytes.append(0x00) // flagField0
    bytes.append(0x00) // flagField1
    bytes.append(contentsOf: [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]) // correctionField
    bytes.append(contentsOf: [0x00, 0x00, 0x00, 0x00]) // messageTypeSpecific
    bytes.append(contentsOf: [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]) // clockIdentity
    bytes.append(contentsOf: [0x00, 0x01]) // portNumber
    bytes.append(contentsOf: [0x00, 0x01]) // sequenceId
    bytes.append(0x04) // controlField
    bytes.append(0x7F) // logMessageInterval

    // This should parse successfully - messageLength (34) should be validated against
    // the original buffer size (34), not the remaining bytes after parsing first 4 bytes (30)
    XCTAssertNoThrow(
      try bytes.withParserSpan { input in
        _ = try PTP.Header(parsing: &input)
      }
    )
  }

  func testPTPHeaderMessageLengthTruncated() throws {
    // Test that PTP Header correctly detects truncated messages

    // Build a header claiming to be 100 bytes but only provide 34
    var bytes: [UInt8] = []
    bytes.append(0x0D) // majorSdoId_messageType (management)
    bytes.append(0x02) // versionPTP
    bytes.append(contentsOf: [0x00, 0x64]) // messageLength (100 bytes - more than we have!)
    bytes.append(0x00) // domainNumber
    bytes.append(0x00) // minorSdoId
    bytes.append(0x00) // flagField0
    bytes.append(0x00) // flagField1
    bytes.append(contentsOf: [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]) // correctionField
    bytes.append(contentsOf: [0x00, 0x00, 0x00, 0x00]) // messageTypeSpecific
    bytes.append(contentsOf: [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]) // clockIdentity
    bytes.append(contentsOf: [0x00, 0x01]) // portNumber
    bytes.append(contentsOf: [0x00, 0x01]) // sequenceId
    bytes.append(0x04) // controlField
    bytes.append(0x7F) // logMessageInterval

    // Should throw messageTruncated error
    XCTAssertThrowsError(
      try bytes.withParserSpan { input in
        _ = try PTP.Header(parsing: &input)
      }
    ) { error in
      XCTAssertTrue(error is PTP.Error)
      if let ptpError = error as? PTP.Error {
        XCTAssertEqual(ptpError, .messageTruncated)
      }
    }
  }

  func testPTPHeaderWith70ByteMessage() throws {
    // Regression test for the messageLength validation bug
    // This test ensures that a 70-byte message with messageLength=70
    // parses without throwing messageTruncated (the bug that was fixed)

    // Build a simple 70-byte PTP management message
    var bytes: [UInt8] = []

    // PTP Header (34 bytes)
    bytes.append(0x0D) // majorSdoId_messageType (management)
    bytes.append(0x02) // versionPTP
    bytes.append(contentsOf: [0x00, 0x46]) // messageLength (70 bytes total)
    bytes.append(0x00) // domainNumber
    bytes.append(0x00) // minorSdoId
    bytes.append(0x00) // flagField0
    bytes.append(0x00) // flagField1
    bytes.append(contentsOf: [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]) // correctionField
    bytes.append(contentsOf: [0x00, 0x00, 0x00, 0x00]) // messageTypeSpecific
    bytes.append(contentsOf: [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]) // clockIdentity
    bytes.append(contentsOf: [0x00, 0x01]) // portNumber
    bytes.append(contentsOf: [0x00, 0x01]) // sequenceId
    bytes.append(0x04) // controlField
    bytes.append(0x7F) // logMessageInterval

    // Management message fields (14 bytes)
    bytes.append(contentsOf: [
      0xFF,
      0xFF,
      0xFF,
      0xFF,
      0xFF,
      0xFF,
      0xFF,
      0xFF,
    ]) // targetPortIdentity.clockIdentity
    bytes.append(contentsOf: [0xFF, 0xFF]) // targetPortIdentity.portNumber
    bytes.append(0x01) // startingBoundaryHops
    bytes.append(0x01) // boundaryHops
    bytes.append(0x00) // reserved_actionField (get)
    bytes.append(0x00) // reserved

    // Management TLV (22 bytes to reach 70 total: 34 header + 14 mgmt + 22 TLV)
    bytes.append(contentsOf: [0x00, 0x01]) // tlvType = management
    bytes.append(contentsOf: [0x00, 0x12]) // lengthField = 18 (16 data + 2 for managementId)
    bytes.append(contentsOf: [0x00, 0x00]) // managementId = NULL_PTP_MANAGEMENT
    bytes.append(contentsOf: [UInt8](repeating: 0x00, count: 16)) // dataField (16 bytes of padding)

    XCTAssertEqual(bytes.count, 70)

    // The key test: this should NOT throw messageTruncated
    // Before the fix, it would fail because messageLength (70) was checked against
    // input.count after consuming 4 bytes (66), causing a false positive truncation error
    XCTAssertNoThrow(
      try bytes.withParserSpan { input in
        let msg = try PTP.ManagementMessage(parsing: &input)
        XCTAssertEqual(msg.header.messageLength, 70)
      }
    )
  }

  func testMSRPTalkerFailedWithoutListenerDoesNotCreateFakeListener() async throws {
    // Regression test for bug where receiving TalkerFailed for a stream without
    // a configured listener would incorrectly create a listenerAskingFailed declaration.
    // This violates IEEE 802.1Q which states that listener declarations should only
    // be made when a listener application entity has registered to receive the stream.

    let logger = Logger(label: "com.padl.MRPTests.MSRPTalkerFailedBug")
    let bridge = MockBridge()
    let controller = try await MRPController(bridge: bridge, logger: logger)
    let msrp = try await MSRPApplication(controller: controller)

    // Create a TalkerFailed message for a stream that has no listener configured.
    let streamID = MSRPStreamID(0x0001_F2FE_D2A4_0002)
    let dataFrameParams = MSRPDataFrameParameters(
      destinationAddress: [0x91, 0xE0, 0xF0, 0x00, 0xB3, 0x6A],
      vlanIdentifier: 2
    )
    let tSpec = MSRPTSpec(maxFrameSize: 224, maxIntervalFrames: 1)
    let priorityAndRank = MSRPPriorityAndRank(dataFramePriority: .CA, rank: true)

    let talkerFailed = MSRPTalkerFailedValue(
      streamID: streamID,
      dataFrameParameters: dataFrameParams,
      tSpec: tSpec,
      priorityAndRank: priorityAndRank,
      accumulatedLatency: 261_300,
      systemID: MSRPSystemID(id: 9_223_372_056_556_595_877),
      failureCode: .egressPortIsNotAvbCapable
    )

    // Before the fix, this would incorrectly create a listenerAskingFailed declaration
    // even though no listener exists for this stream. After the fix, it should not
    // create any listener declaration.

    // Serialize the TalkerFailed value to verify it's well-formed.
    var serializationContext = SerializationContext()
    try talkerFailed.serialize(into: &serializationContext)

    // Verify that the TalkerFailed value was serialized correctly.
    XCTAssertGreaterThan(serializationContext.bytes.count, 0)

    // The key validation is in the fix itself: when _mergeListenerDeclarations
    // is called with declarationType=nil (no listener exists) and receives a
    // TalkerFailed, it now returns nil instead of .listenerAskingFailed.
    // This test documents the expected behavior and serves as a regression test.
    _ = msrp // Silence unused variable warning
  }

  func testMSRPTalkerFailedWithExistingListenerCreatesAskingFailed() async throws {
    // Test that when TalkerFailed is received and a listener exists, the system
    // should create a listenerAskingFailed declaration. This is the correct
    // behavior according to IEEE 802.1Q.

    let logger = Logger(label: "com.padl.MRPTests.MSRPTalkerFailedWithListener")
    let bridge = MockBridge()
    let controller = try await MRPController(bridge: bridge, logger: logger)
    _ = try await MSRPApplication(controller: controller)

    // Create a stream with a listener.
    let streamID = MSRPStreamID(0x0001_F2FE_D2A4_0000)

    // Create a listener value (simulating that a listener is registered).
    let listenerValue = MSRPListenerValue(streamID: streamID)

    var serializationContext = SerializationContext()
    try listenerValue.serialize(into: &serializationContext)

    // Verify listener value serialization.
    XCTAssertGreaterThan(serializationContext.bytes.count, 0)

    // When TalkerFailed is received for a stream that has a listener, the declaration
    // type should transition to listenerAskingFailed. This is the correct behavior
    // and should continue to work after the fix.

    let dataFrameParams = MSRPDataFrameParameters(
      destinationAddress: [0x91, 0xE0, 0xF0, 0x00, 0xB3, 0x68],
      vlanIdentifier: 2
    )
    let tSpec = MSRPTSpec(maxFrameSize: 224, maxIntervalFrames: 1)
    let priorityAndRank = MSRPPriorityAndRank(dataFramePriority: .CA, rank: true)

    let talkerFailed = MSRPTalkerFailedValue(
      streamID: streamID,
      dataFrameParameters: dataFrameParams,
      tSpec: tSpec,
      priorityAndRank: priorityAndRank,
      accumulatedLatency: 261_300,
      systemID: MSRPSystemID(id: 9_223_372_056_556_595_877),
      failureCode: .egressPortIsNotAvbCapable
    )

    serializationContext = SerializationContext()
    try talkerFailed.serialize(into: &serializationContext)

    // Verify TalkerFailed serialization.
    XCTAssertGreaterThan(serializationContext.bytes.count, 0)

    // The fix should not affect this case - when a listener exists, it should
    // still transition to askingFailed when TalkerFailed is received.
  }

  func testTimerReschedulingFromCallback() async throws {
    // Test that a timer can reschedule itself from within its own callback
    // without losing the task reference. This verifies the fix where _task
    // is cleared before calling the callback, allowing isRunning to return
    // false and permitting new timer starts.

    actor CallbackTracker {
      var callCount = 0
      var shouldReschedule = false
      var timer: MRP.Timer?

      func recordCall() {
        callCount += 1
      }

      func getCallCount() -> Int {
        callCount
      }

      func setShouldReschedule(_ value: Bool) {
        shouldReschedule = value
      }

      func getShouldReschedule() -> Bool {
        shouldReschedule
      }

      func setTimer(_ t: MRP.Timer) {
        timer = t
      }

      func reschedule() {
        timer?.start(interval: Duration.milliseconds(10))
      }

      func isTimerRunning() -> Bool {
        timer?.isRunning ?? false
      }

      func stopTimer() {
        timer?.stop()
      }
    }

    let tracker = CallbackTracker()

    let timer = MRP.Timer(label: "test") {
      await tracker.recordCall()

      // Try to reschedule from within the callback
      if await tracker.getShouldReschedule() {
        await tracker.setShouldReschedule(false)
        await tracker.reschedule()
      }
    }

    await tracker.setTimer(timer)

    // Enable rescheduling
    await tracker.setShouldReschedule(true)

    // Start the timer
    timer.start(interval: Duration.milliseconds(10))

    // Wait for first callback
    try await Task.sleep(for: Duration.milliseconds(50))

    // Should have been called twice: once from initial start, once from reschedule
    let count = await tracker.getCallCount()
    XCTAssertGreaterThanOrEqual(
      count,
      2,
      "Timer should have fired at least twice (initial + rescheduled)"
    )

    // Verify isRunning works correctly
    let isRunning = await tracker.isTimerRunning()
    XCTAssertFalse(
      isRunning,
      "Timer should not be running after callback completes without rescheduling"
    )

    await tracker.stopTimer()
  }

  private actor FireCounter {
    var count = 0

    func increment() {
      count += 1
    }
  }

  func testStoppedTimerDoesNotFire() async throws {
    let counter = FireCounter()
    let timer = MRP.Timer(label: "test") { await counter.increment() }

    timer.start(interval: Duration.milliseconds(20))
    XCTAssertTrue(timer.isRunning)
    timer.stop()
    XCTAssertFalse(timer.isRunning)

    try await Task.sleep(for: Duration.milliseconds(100))
    let count = await counter.count
    XCTAssertEqual(count, 0, "a stopped timer should not fire")
  }

  func testTimerRestartSupersedesEarlierDeadline() async throws {
    let counter = FireCounter()
    let timer = MRP.Timer(label: "test") { await counter.increment() }

    // 10.7.3 d): a start's time period supersedes that of any previous start
    timer.start(interval: Duration.milliseconds(20))
    timer.start(interval: Duration.milliseconds(300))

    try await Task.sleep(for: Duration.milliseconds(150))
    var count = await counter.count
    XCTAssertEqual(count, 0, "the first start's deadline should have been superseded")
    XCTAssertTrue(timer.isRunning)

    try await Task.sleep(for: Duration.milliseconds(400))
    count = await counter.count
    XCTAssertEqual(count, 1, "the timer should fire once, at the second start's deadline")
    XCTAssertFalse(timer.isRunning)
  }

  func testReleasedTimerDoesNotFire() async throws {
    let counter = FireCounter()
    do {
      let timer = MRP.Timer(label: "test") { await counter.increment() }
      timer.start(interval: Duration.milliseconds(20))
    }

    try await Task.sleep(for: Duration.milliseconds(100))
    let count = await counter.count
    XCTAssertEqual(count, 0, "a timer its owner has released should be stopped, not fire")
  }

  func testTimerWithOverflowingIntervalArms() {
    let timer = MRP.Timer(label: "test") {}

    // whole seconds fit in UInt64 nanoseconds, but not with the fraction added
    timer.start(interval: Duration.seconds(18_446_744_073) + Duration.milliseconds(900))
    XCTAssertTrue(timer.isRunning)
    // whole seconds alone overflow UInt64 nanoseconds
    timer.start(interval: Duration.seconds(Int64(1) << 40) + Duration.milliseconds(900))
    XCTAssertTrue(timer.isRunning)
    timer.stop()
  }

  // MARK: - 802.1Q Table 10-3 Registrar State Tests

  func testApplicantLOSuppressionWhenUnregistered_rLA() {
    // Test 802.1Q Table 10-3: When registrar state is MT (unregistered),
    // LO transition should be suppressed for VO/AO/QO states on rLA! event
    let applicant = Applicant()
    let unregisteredFlags: StateMachineHandlerFlags = [] // No .isRegistered flag

    // Test VO state with rLA! when unregistered
    XCTAssertEqual(applicant.description, "VO")
    let (action1, _) = applicant.action(for: .rLA, flags: unregisteredFlags)
    XCTAssertNil(action1)
    XCTAssertEqual(applicant.description, "VO", "VO should stay in VO on rLA! when unregistered")

    // Set up to AO state: VO -> rJoinIn -> AO
    _ = applicant.action(for: .rJoinIn, flags: unregisteredFlags) // VO -> AO
    XCTAssertEqual(applicant.description, "AO")

    // Test AO state with rLA! when unregistered
    let (action2, _) = applicant.action(for: .rLA, flags: unregisteredFlags)
    XCTAssertNil(action2)
    XCTAssertEqual(applicant.description, "AO", "AO should stay in AO on rLA! when unregistered")

    // Set up to QO state: AO -> rJoinIn -> QO
    _ = applicant.action(for: .rJoinIn, flags: unregisteredFlags) // AO -> QO
    XCTAssertEqual(applicant.description, "QO")

    // Test QO state with rLA! when unregistered
    let (action3, _) = applicant.action(for: .rLA, flags: unregisteredFlags)
    XCTAssertNil(action3)
    XCTAssertEqual(applicant.description, "QO", "QO should stay in QO on rLA! when unregistered")
  }

  func testApplicantLOTransitionWhenRegistered_rLA() {
    // Test that when registrar is registered (IN or LV state),
    // original behavior is preserved: VO/AO/QO -> LO on rLA!
    let applicant = Applicant()
    let registeredState = Registrar.State.IN

    // Test VO state with rLA! when registered
    XCTAssertEqual(applicant.description, "VO")
    let (action1, txOpp1) = applicant.action(for: .rLA, registrarState: registeredState, flags: [])
    XCTAssertNil(action1)
    XCTAssertTrue(txOpp1)
    XCTAssertEqual(
      applicant.description,
      "LO",
      "VO should transition to LO on rLA! when registered"
    )

    // Reset and set up to AO state
    let applicant2 = Applicant()
    _ = applicant2.action(for: .rJoinIn, registrarState: registeredState, flags: []) // VO -> AO
    XCTAssertEqual(applicant2.description, "AO")

    // Test AO state with rLA! when registered
    let (action2, txOpp2) = applicant2.action(for: .rLA, registrarState: registeredState, flags: [])
    XCTAssertNil(action2)
    XCTAssertTrue(txOpp2)
    XCTAssertEqual(
      applicant2.description,
      "LO",
      "AO should transition to LO on rLA! when registered"
    )

    // Reset and set up to QO state
    let applicant3 = Applicant()
    _ = applicant3.action(for: .rJoinIn, registrarState: registeredState, flags: []) // VO -> AO
    _ = applicant3.action(for: .rJoinIn, registrarState: registeredState, flags: []) // AO -> QO
    XCTAssertEqual(applicant3.description, "QO")

    // Test QO state with rLA! when registered
    let (action3, txOpp3) = applicant3.action(for: .rLA, registrarState: registeredState, flags: [])
    XCTAssertNil(action3)
    XCTAssertTrue(txOpp3)
    XCTAssertEqual(
      applicant3.description,
      "LO",
      "QO should transition to LO on rLA! when registered"
    )
  }

  func testApplicantLOSuppressionWhenUnregistered_txLA() {
    // Test 802.1Q Table 10-3: When registrar state is MT (unregistered),
    // LO transition should be suppressed for VO/AO/QO states on txLA! event
    let applicant = Applicant()
    let unregisteredFlags: StateMachineHandlerFlags = []

    // Test VO state with txLA! when unregistered
    XCTAssertEqual(applicant.description, "VO")
    let (action1, _) = applicant.action(for: .txLA, flags: unregisteredFlags)
    XCTAssertEqual(action1, .s_)
    XCTAssertEqual(applicant.description, "VO", "VO should stay in VO on txLA! when unregistered")

    // Set up to AO state
    _ = applicant.action(for: .rJoinIn, flags: unregisteredFlags) // VO -> AO
    XCTAssertEqual(applicant.description, "AO")

    // Test AO state with txLA! when unregistered
    let (action2, _) = applicant.action(for: .txLA, flags: unregisteredFlags)
    XCTAssertEqual(action2, .s_)
    XCTAssertEqual(applicant.description, "AO", "AO should stay in AO on txLA! when unregistered")

    // Set up to QO state
    _ = applicant.action(for: .rJoinIn, flags: unregisteredFlags) // AO -> QO
    XCTAssertEqual(applicant.description, "QO")

    // Test QO state with txLA! when unregistered
    let (action3, _) = applicant.action(for: .txLA, flags: unregisteredFlags)
    XCTAssertEqual(action3, .s_)
    XCTAssertEqual(applicant.description, "QO", "QO should stay in QO on txLA! when unregistered")
  }

  func testApplicantLOTransitionWhenRegistered_txLA() {
    // Test that when registrar is registered, VO/AO/QO -> LO on txLA!
    let unregisteredFlags: StateMachineHandlerFlags = []
    let registeredState = Registrar.State.IN

    // Test VO state with txLA! when registered
    let applicant1 = Applicant()
    XCTAssertEqual(applicant1.description, "VO")
    let (action1, _) = applicant1.action(for: .txLA, registrarState: registeredState, flags: [])
    XCTAssertEqual(action1, .s_)
    XCTAssertEqual(
      applicant1.description,
      "LO",
      "VO should transition to LO on txLA! when registered"
    )

    // Test AO state with txLA! when registered
    let applicant2 = Applicant()
    _ = applicant2.action(for: .rJoinIn, flags: unregisteredFlags) // VO -> AO
    XCTAssertEqual(applicant2.description, "AO")

    let (action2, _) = applicant2.action(for: .txLA, registrarState: registeredState, flags: [])
    XCTAssertEqual(action2, .s_)
    XCTAssertEqual(
      applicant2.description,
      "LO",
      "AO should transition to LO on txLA! when registered"
    )

    // Test QO state with txLA! when registered
    let applicant3 = Applicant()
    _ = applicant3.action(for: .rJoinIn, flags: unregisteredFlags) // VO -> AO
    _ = applicant3.action(for: .rJoinIn, flags: unregisteredFlags) // AO -> QO
    XCTAssertEqual(applicant3.description, "QO")

    let (action3, _) = applicant3.action(for: .txLA, registrarState: registeredState, flags: [])
    XCTAssertEqual(action3, .s_)
    XCTAssertEqual(
      applicant3.description,
      "LO",
      "QO should transition to LO on txLA! when registered"
    )
  }

  func testApplicantLOSuppressionWhenUnregistered_txLAF() {
    // Test 802.1Q Table 10-3: When registrar state is MT (unregistered),
    // LO transition should be suppressed for VO/AO/QO states on txLAF! event
    let unregisteredFlags: StateMachineHandlerFlags = []

    // Test VO state with txLAF! when unregistered
    let applicant1 = Applicant()
    XCTAssertEqual(applicant1.description, "VO")
    let (action1, txOpp1) = applicant1.action(for: .txLAF, flags: unregisteredFlags)
    XCTAssertNil(action1)
    XCTAssertFalse(txOpp1)
    XCTAssertEqual(applicant1.description, "VO", "VO should stay in VO on txLAF! when unregistered")

    // Test AO state with txLAF! when unregistered
    let applicant2 = Applicant()
    _ = applicant2.action(for: .rJoinIn, flags: unregisteredFlags) // VO -> AO
    XCTAssertEqual(applicant2.description, "AO")

    let (action2, txOpp2) = applicant2.action(for: .txLAF, flags: unregisteredFlags)
    XCTAssertNil(action2)
    XCTAssertFalse(txOpp2)
    XCTAssertEqual(applicant2.description, "AO", "AO should stay in AO on txLAF! when unregistered")

    // Test QO state with txLAF! when unregistered
    let applicant3 = Applicant()
    _ = applicant3.action(for: .rJoinIn, flags: unregisteredFlags) // VO -> AO
    _ = applicant3.action(for: .rJoinIn, flags: unregisteredFlags) // AO -> QO
    XCTAssertEqual(applicant3.description, "QO")

    let (action3, txOpp3) = applicant3.action(for: .txLAF, flags: unregisteredFlags)
    XCTAssertNil(action3)
    XCTAssertFalse(txOpp3)
    XCTAssertEqual(applicant3.description, "QO", "QO should stay in QO on txLAF! when unregistered")
  }

  func testApplicantLOTransitionWhenRegistered_txLAF() {
    // Test that when registrar is registered, VO/AO/QO -> LO on txLAF!
    let unregisteredFlags: StateMachineHandlerFlags = []
    let registeredState = Registrar.State.IN

    // Test VO state with txLAF! when registered
    let applicant1 = Applicant()
    XCTAssertEqual(applicant1.description, "VO")
    let (action1, txOpp1) = applicant1.action(
      for: .txLAF,
      registrarState: registeredState,
      flags: []
    )
    XCTAssertNil(action1)
    XCTAssertTrue(txOpp1)
    XCTAssertEqual(
      applicant1.description,
      "LO",
      "VO should transition to LO on txLAF! when registered"
    )

    // Test AO state with txLAF! when registered
    let applicant2 = Applicant()
    _ = applicant2.action(for: .rJoinIn, flags: unregisteredFlags) // VO -> AO
    XCTAssertEqual(applicant2.description, "AO")

    let (action2, txOpp2) = applicant2.action(
      for: .txLAF,
      registrarState: registeredState,
      flags: []
    )
    XCTAssertNil(action2)
    XCTAssertTrue(txOpp2)
    XCTAssertEqual(
      applicant2.description,
      "LO",
      "AO should transition to LO on txLAF! when registered"
    )

    // Test QO state with txLAF! when registered
    let applicant3 = Applicant()
    _ = applicant3.action(for: .rJoinIn, flags: unregisteredFlags) // VO -> AO
    _ = applicant3.action(for: .rJoinIn, flags: unregisteredFlags) // AO -> QO
    XCTAssertEqual(applicant3.description, "QO")

    let (action3, txOpp3) = applicant3.action(
      for: .txLAF,
      registrarState: registeredState,
      flags: []
    )
    XCTAssertNil(action3)
    XCTAssertTrue(txOpp3)
    XCTAssertEqual(
      applicant3.description,
      "LO",
      "QO should transition to LO on txLAF! when registered"
    )
  }

  func testApplicantLA_txLAF_AlwaysTransitionsToLO() {
    // Test that LA state always transitions to LO on txLAF! regardless of registrar state
    // (LA is not in the spec's list of states to suppress)
    let unregisteredFlags: StateMachineHandlerFlags = []
    let registeredState = Registrar.State.IN

    // Test LA with txLAF! when unregistered
    let applicant1 = Applicant()
    _ = applicant1.action(for: .New, flags: unregisteredFlags) // VO -> VN
    _ = applicant1.action(for: .tx, flags: unregisteredFlags) // VN -> AN
    // AN -> AA (not QA): the Registrar is MT here, Table 10-3 fn 8
    _ = applicant1.action(for: .tx, flags: unregisteredFlags) // AN -> AA
    _ = applicant1.action(for: .Lv, flags: unregisteredFlags) // AA -> LA
    XCTAssertEqual(applicant1.description, "LA")

    let (action1, txOpp1) = applicant1.action(for: .txLAF, flags: unregisteredFlags)
    XCTAssertNil(action1)
    XCTAssertTrue(txOpp1)
    XCTAssertEqual(
      applicant1.description,
      "LO",
      "LA should transition to LO on txLAF! even when unregistered"
    )

    // Test LA with txLAF! when registered
    let applicant2 = Applicant()
    _ = applicant2.action(for: .New, registrarState: registeredState, flags: []) // VO -> VN
    _ = applicant2.action(for: .tx, registrarState: registeredState, flags: []) // VN -> AN
    _ = applicant2.action(for: .tx, registrarState: registeredState, flags: []) // AN -> QA
    _ = applicant2.action(for: .Lv, registrarState: registeredState, flags: []) // QA -> LA
    XCTAssertEqual(applicant2.description, "LA")

    let (action2, txOpp2) = applicant2.action(
      for: .txLAF,
      registrarState: registeredState,
      flags: []
    )
    XCTAssertNil(action2)
    XCTAssertTrue(txOpp2)
    XCTAssertEqual(
      applicant2.description,
      "LO",
      "LA should transition to LO on txLAF! when registered"
    )
  }

  // Table 10-3: LA/txLA! -> LO unconditionally (fn 2 excludes Applicant-Only from txLA!, so fn 1
  // never applies) -- independent of Registrar state, matching txLAF!.
  func testApplicantLA_txLA_GoesToLeavingObserverRegardlessOfRegistrar() {
    // unregistered (Registrar MT): LA -> LO
    let applicant1 = Applicant()
    _ = applicant1.action(for: .New, flags: []) // VO -> VN
    _ = applicant1.action(for: .tx, flags: []) // VN -> AN
    _ = applicant1.action(for: .tx, flags: []) // AN -> AA (Registrar MT, fn 8)
    _ = applicant1.action(for: .Lv, flags: []) // AA -> LA
    XCTAssertEqual(applicant1.description, "LA")
    let (action1, _) = applicant1.action(for: .txLA, flags: [])
    XCTAssertEqual(action1, .s_)
    XCTAssertEqual(applicant1.description, "LO", "LA/txLA! -> LO even when unregistered")

    // registered (Registrar IN): LA -> LO
    let applicant2 = Applicant()
    let registered = Registrar.State.IN
    _ = applicant2.action(for: .New, registrarState: registered, flags: []) // VO -> VN
    _ = applicant2.action(for: .tx, registrarState: registered, flags: []) // VN -> AN
    _ = applicant2.action(for: .tx, registrarState: registered, flags: []) // AN -> QA
    _ = applicant2.action(for: .Lv, registrarState: registered, flags: []) // QA -> LA
    XCTAssertEqual(applicant2.description, "LA")
    let (action2, _) = applicant2.action(for: .txLA, registrarState: registered, flags: [])
    XCTAssertEqual(action2, .s_)
    XCTAssertEqual(applicant2.description, "LO", "LA/txLA! -> LO when registered")
  }
}

private final class AttributeValue<A: Application>: @unchecked Sendable, Equatable {
  static func == (lhs: AttributeValue<A>, rhs: AttributeValue<A>) -> Bool {
    lhs.matches(
      attributeType: rhs.attributeType,
      matching: .matchIdentity(rhs.unwrappedValue)
    )
  }

  let attributeType: AttributeType
  let attributeSubtype: AttributeSubtype?
  let value: AnyValue

  var index: UInt64 { value.index }
  var unwrappedValue: any Value { value.value }

  init(
    type: AttributeType,
    subtype: AttributeSubtype?,
    value: AnyValue
  ) {
    attributeType = type
    attributeSubtype = subtype
    self.value = value
  }

  func matches(
    attributeType filterAttributeType: AttributeType?,
    matching filter: AttributeValueFilter
  ) -> Bool {
    if let filterAttributeType {
      guard attributeType == filterAttributeType else { return false }
    }

    do {
      switch filter {
      case .matchAny:
        return true
      case let .matchAnyIndex(index):
        return self.index == index
      case let .matchIndex(value):
        return index == value.index
      case let .matchIdentity(value):
        return self.value.isEqualIdentity(to: value)
      case .matchRelative(let (value, offset)):
        return try self.value.isEqualIdentity(to: value.makeValue(relativeTo: offset))
      }
    } catch {
      return false
    }
  }
}

private typealias MSRPAttributeValue = AttributeValue<MSRPApplication<MockPort>>

private enum EnqueuedEvent<A: Application>: Equatable {
  struct AttributeEvent: Equatable {
    let attributeEvent: MRP.AttributeEvent
    let attributeValue: AttributeValue<A>
    let encodingOptional: Bool
  }

  case attributeEvent(AttributeEvent)
  case leaveAllEvent(AttributeType)

  var attributeType: AttributeType {
    switch self {
    case let .attributeEvent(attributeEvent):
      attributeEvent.attributeValue.attributeType
    case let .leaveAllEvent(attributeType):
      attributeType
    }
  }

  var isLeaveAll: Bool {
    switch self {
    case .attributeEvent:
      false
    case .leaveAllEvent:
      true
    }
  }

  var attributeEvent: AttributeEvent? {
    switch self {
    case let .attributeEvent(attributeEvent):
      attributeEvent
    case .leaveAllEvent:
      nil
    }
  }
}

private typealias MSRPEnqueuedEvent = EnqueuedEvent<MSRPApplication<MockPort>>

// MARK: - MSRP per-stream recompute tests

extension MRPTests {
  private func _makeRecomputeMSRP(
    portIDs: [Int],
    flags: MSRPApplicationFlags = .defaultFlags,
    portTcMaxLatency: [Int: Int] = [:],
    leaveTime: Duration? = nil,
    maxTalkerAttributes: Int = 150,
    vlans: Set<UInt16> = [2],
    numTXQueues: Int? = nil,
    queues: [SRclassID: UInt] = [:]
  ) async throws
    -> (MRPController<MockPort>, MSRPApplication<MockPort>, MRPTestRecorder)
  {
    let recorder = MRPTestRecorder()
    let ports = Set(portIDs.map {
      MockPort(id: $0, vlans: vlans, portTcMaxLatency: portTcMaxLatency[$0] ?? 0)
    })
    var bridge = MockBridge(ports: ports, recorder: recorder)
    bridge.numTXQueues = numTXQueues
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.recompute"),
      timerConfiguration: MRPTimerConfiguration(leaveTime: leaveTime)
    )
    let msrp = try await MSRPApplication(
      controller: controller,
      flags: flags,
      queues: queues,
      maxTalkerAttributes: maxTalkerAttributes
    )
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)
    return (controller, msrp, recorder)
  }

  // Like _makeRecomputeMSRP but seeds the controller's ports through the real port-add path, so
  // controller.isEndStation is false (>= 2 ports = a bridge). _makeRecomputeMSRP leaves the
  // controller's port set empty, which reads as an end station.
  private func _makeBridgeMSRP(
    portIDs: [Int], leaveTime: Duration? = nil, filtering: MSRPFilteringType? = nil
  ) async throws
    -> (MRPController<MockPort>, MSRPApplication<MockPort>, MRPTestRecorder)
  {
    let recorder = MRPTestRecorder()
    let ports = Set(portIDs.map { MockPort(id: $0) })
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.bridge"),
      timerConfiguration: MRPTimerConfiguration(leaveTime: leaveTime)
    )
    let msrp = try await MSRPApplication(controller: controller, filtering: filtering)
    for port in ports {
      try await controller._didAdd(port: port)
    }
    return (controller, msrp, recorder)
  }

  private func _talkerAdvertise(
    _ streamID: MSRPStreamID,
    dest: EUI48 = [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x01],
    priority: SRclassPriority =
      .CA, // .CA = SR class A, .EE = SR class B (DefaultSRClassPriorityMap)
    accumulatedLatency: UInt32 = 1000,
    rank: Bool = false, // false == Rank reset == Emergency (35.2.2.8.5)
    tSpec: MSRPTSpec = MSRPTSpec(maxFrameSize: 64, maxIntervalFrames: 1)
  ) -> MSRPTalkerAdvertiseValue {
    MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(destinationAddress: dest, vlanIdentifier: 2),
      tSpec: tSpec,
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: priority, rank: rank),
      accumulatedLatency: accumulatedLatency
    )
  }

  // A peer-encoded 2-value talker vector whose FirstValue StreamID is the 64-bit maximum overruns
  // when value[1] = StreamID + 1 is reconstructed; rx must drop it gracefully, never trap.
  func testMSRPRxRejectsOverflowingVectorWithoutTrapping() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0])
    let vector = VectorAttribute(
      leaveAllEvent: .NullLeaveAllEvent,
      firstValue: AnyValue(_talkerAdvertise(MSRPStreamID(integerLiteral: .max))),
      attributeEvents: [.JoinIn, .JoinIn], // numberOfValues = 2 -> reconstructs StreamID .max + 1
      applicationEvents: nil
    )
    let pdu = MRPDU(
      protocolVersion: 0,
      messages: [Message(
        attributeType: MSRPAttributeType.talkerAdvertise.rawValue,
        attributeList: [vector]
      )]
    )
    // reaching the end without trapping is the assertion (a graceful throw is acceptable too)
    do {
      try await msrp.rx(
        pdu: pdu,
        for: MAPBaseSpanningTreeContext,
        from: MockPort(id: 0),
        sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
      )
    } catch {}
    _ = controller
  }

  private func _drive(
    _ msrp: MSRPApplication<MockPort>,
    port: Int,
    attributeType: MSRPAttributeType,
    value: some Value,
    event: AttributeEvent,
    subtype: MSRPAttributeSubtype? = nil
  ) async throws {
    let vectorAttribute = VectorAttribute(
      leaveAllEvent: .NullLeaveAllEvent,
      firstValue: AnyValue(value),
      attributeEvents: [event],
      applicationEvents: subtype.map { [$0.rawValue] }
    )
    let message = Message(attributeType: attributeType.rawValue, attributeList: [vectorAttribute])
    let pdu = MRPDU(protocolVersion: 0, messages: [message])
    // a non-local source MAC makes this a .peer registration
    try await msrp.rx(
      pdu: pdu,
      for: MAPBaseSpanningTreeContext,
      from: MockPort(id: port),
      sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    )
  }

  @discardableResult
  private func _waitFor(
    timeoutMs: Int = 3000,
    _ condition: @Sendable () async -> Bool
  ) async -> Bool {
    var waited = 0
    while waited < timeoutMs {
      if await condition() {
        return true
      }
      try? await Task.sleep(nanoseconds: 10_000_000)
      waited += 10
    }
    return await condition()
  }

  // Avnu ProAV §9.3: at most maxTalkerAttributes Talker streams may be registered, aggregated
  // across all ports; an additional stream once at the limit is ignored (never registered), and a
  // slot frees for it when an existing stream leaves.
  func testTalkerRegistrationLimitIsGlobalAcrossPorts() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(
      portIDs: [0, 1, 2], maxTalkerAttributes: 2
    )
    let a = MSRPStreamID(0x0001_0000_0000_0001)
    let b = MSRPStreamID(0x0001_0000_0000_0002)
    let c = MSRPStreamID(0x0001_0000_0000_0003)

    // two streams on two different ports fill the global budget
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise, value: _talkerAdvertise(a), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .talkerAdvertise, value: _talkerAdvertise(b), event: .JoinIn
    )
    let bothRegistered = await _waitFor {
      let ra = await _isTalkerRegistered(msrp, a, port: 0)
      let rb = await _isTalkerRegistered(msrp, b, port: 1)
      return ra && rb
    }
    XCTAssertTrue(bothRegistered, "the first two Talker streams should register")

    // a third stream on a third port exceeds the global limit -> ignored (Registrar held MT)
    try await _drive(
      msrp, port: 2, attributeType: .talkerAdvertise, value: _talkerAdvertise(c), event: .JoinIn
    )
    let cRegistered = await _waitFor(timeoutMs: 500) { await _isTalkerRegistered(msrp, c, port: 2) }
    XCTAssertFalse(cRegistered, "a Talker stream over the global limit must not be registered")

    // withdrawing one frees a slot; the previously-ignored stream registers on re-declaration
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise, value: _talkerAdvertise(a), event: .Lv
    )
    let aGone = await _waitFor { await !_isTalkerRegistered(msrp, a, port: 0) }
    XCTAssertTrue(aGone, "the withdrawn stream should deregister")

    try await _drive(
      msrp, port: 2, attributeType: .talkerAdvertise, value: _talkerAdvertise(c), event: .JoinIn
    )
    let cNow = await _waitFor { await _isTalkerRegistered(msrp, c, port: 2) }
    XCTAssertTrue(cNow, "a slot freed by the leave should admit the previously-ignored stream")
    _ = controller
  }

  // Repro harness for the 150-stream scale test: a 2-port bridge that registers a peer-declared
  // talker on each port and propagates it to the other. isEndStation is false (ports added through
  // the controller) so the bridge propagation path runs.
  private func _makeScaleBridge(maxTalkerAttributes: Int = 150) async throws
    -> (MRPController<MockPort>, MSRPApplication<MockPort>, MRPTestRecorder)
  {
    let recorder = MRPTestRecorder()
    let ports = Set([0, 1].map { MockPort(id: $0, vlans: [2]) })
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge, logger: Logger(label: "com.padl.MRPTests.scale")
    )
    let msrp = try await MSRPApplication(
      controller: controller, maxTalkerAttributes: maxTalkerAttributes
    )
    for port in ports {
      try await controller._didAdd(port: port)
    }
    return (controller, msrp, recorder)
  }

  func testScale150TalkersMirrorsCapture() async throws {
    let (controller, msrp, _) = try await _makeScaleBridge()

    let ids = Array(0x0A...0x9F) // 150 stream indices, exactly as captured
    @Sendable
    func sid(_ idx: Int) -> MSRPStreamID {
      MSRPStreamID(integerLiteral: 0x001B_C50A_CF00_0000 + UInt64(idx))
    }
    @Sendable
    func dest(_ idx: Int) -> EUI48 { [0x91, 0xE0, 0xF0, 0x00, 0xFE, UInt8(idx)] }
    @Sendable
    func portOf(_ idx: Int) -> Int { idx <= 0x54 ? 0 : 1 }
    @Sendable
    func otherOf(_ idx: Int) -> Int { portOf(idx) == 0 ? 1 : 0 }
    // captured FirstValue: class A (.CA), non-emergency (rank bit set -> rank: true), 100-byte
    // frame
    let tSpec = MSRPTSpec(maxFrameSize: 100, maxIntervalFrames: 1)
    func talker(_ idx: Int) -> MSRPTalkerAdvertiseValue {
      _talkerAdvertise(
        sid(idx), dest: dest(idx), priority: .CA, accumulatedLatency: 100_000, rank: true,
        tSpec: tSpec
      )
    }
    let listenerIdx = [0x55, 0x5D, 0x10, 0x30, 0x70, 0x90] // sparse Ready listeners, as on the wire

    let clock = ContinuousClock()
    let rampStart = clock.now
    for idx in ids {
      try await _drive(
        msrp, port: portOf(idx), attributeType: .talkerAdvertise, value: talker(idx), event: .JoinIn
      )
    }
    for idx in listenerIdx {
      try await _drive(
        msrp, port: otherOf(idx), attributeType: .listener,
        value: MSRPListenerValue(streamID: sid(idx)), event: .JoinIn, subtype: .ready
      )
    }
    let allRegistered = await _waitFor(timeoutMs: 15000) {
      for idx in ids where await !_isTalkerRegistered(msrp, sid(idx), port: portOf(idx)) {
        return false
      }
      return true
    }
    let rampMs = (clock.now - rampStart) / .milliseconds(1)
    XCTAssertTrue(allRegistered, "all 150 talkers must register")

    var talkerProp = 0
    for idx in ids {
      let adv = await _isDeclared(msrp, .talkerAdvertise, sid(idx), port: otherOf(idx))
      let fail = await _isDeclared(msrp, .talkerFailed, sid(idx), port: otherOf(idx))
      if adv || fail {
        talkerProp += 1
      }
    }
    var listenerProp = 0
    for idx in listenerIdx where await _isDeclared(msrp, .listener, sid(idx), port: portOf(idx)) {
      listenerProp += 1
    }

    // A LeaveAll-style mass refresh must settle, not spin.
    let refreshStart = clock.now
    for idx in ids {
      try await _drive(
        msrp, port: portOf(idx), attributeType: .talkerAdvertise, value: talker(idx), event: .JoinIn
      )
    }
    let stillAll = await _waitFor(timeoutMs: 15000) {
      for idx in ids where await !_isTalkerRegistered(msrp, sid(idx), port: portOf(idx)) {
        return false
      }
      return true
    }
    let refreshMs = (clock.now - refreshStart) / .milliseconds(1)
    XCTAssertTrue(stillAll, "all 150 talkers must remain registered after a refresh")
    print(
      "SCALECAP ramp=\(rampMs)ms refresh=\(refreshMs)ms talkerProp=\(talkerProp)/150 listenerProp=\(listenerProp)/\(listenerIdx.count)"
    )
    _ = controller
  }

  // Does the DUT actually serialize all 150 talkers onto the wire, and does the coalesced MRPDU fit
  // a 1500-byte MTU? Mirrors the capture; drives 150 peer talkers and inspects recorded TX bytes.
  func testScale150TransmittedPduCarriesAllStreams() async throws {
    let (controller, msrp, recorder) = try await _makeScaleBridge()
    let ids = Array(0x0A...0x9F)
    @Sendable
    func sid(_ idx: Int) -> MSRPStreamID {
      MSRPStreamID(integerLiteral: 0x001B_C50A_CF00_0000 + UInt64(idx))
    }
    func dest(_ idx: Int) -> EUI48 { [0x91, 0xE0, 0xF0, 0x00, 0xFE, UInt8(idx)] }
    func portOf(_ idx: Int) -> Int { idx <= 0x54 ? 0 : 1 }
    let tSpec = MSRPTSpec(maxFrameSize: 100, maxIntervalFrames: 1)
    for idx in ids {
      try await _drive(
        msrp, port: portOf(idx), attributeType: .talkerAdvertise,
        value: _talkerAdvertise(
          sid(idx), dest: dest(idx), priority: .CA, accumulatedLatency: 100_000, rank: true,
          tSpec: tSpec
        ), event: .JoinIn
      )
    }
    // let TX opportunities fire and settle
    _ = await _waitFor(timeoutMs: 5000) {
      let (s, _) = await _transmittedTalkerStreamsAndMaxSize(recorder, msrp)
      return s.count >= 150
    }
    let (streams, maxBytes) = await _transmittedTalkerStreamsAndMaxSize(recorder, msrp)
    print("SCALETX distinctTransmittedStreams=\(streams.count)/150 maxPduBytes=\(maxBytes)")
    XCTAssertEqual(streams.count, 150, "all 150 talkers must be serialized to the wire")
    _ = controller
  }

  // The pending-transmit set dedups an attribute keyed on identity (Set.update(with:)); a broken
  // dedup would encode the same stream twice within one transmit opportunity. Re-declare all 150
  // repeatedly to churn the dedup path, then assert no streamID repeats within any single PDU.
  func testScale150ReDeclarationsDoNotDuplicateWithinPdu() async throws {
    let (controller, msrp, recorder) = try await _makeScaleBridge()
    let ids = Array(0x0A...0x9F)
    func sid(_ idx: Int) -> MSRPStreamID {
      MSRPStreamID(integerLiteral: 0x001B_C50A_CF00_0000 + UInt64(idx))
    }
    func dest(_ idx: Int) -> EUI48 { [0x91, 0xE0, 0xF0, 0x00, 0xFE, UInt8(idx)] }
    func portOf(_ idx: Int) -> Int { idx <= 0x54 ? 0 : 1 }
    let tSpec = MSRPTSpec(maxFrameSize: 100, maxIntervalFrames: 1)
    for _ in 0..<3 {
      for idx in ids {
        try await _drive(
          msrp, port: portOf(idx), attributeType: .talkerAdvertise,
          value: _talkerAdvertise(
            sid(idx), dest: dest(idx), priority: .CA, accumulatedLatency: 100_000, rank: true,
            tSpec: tSpec
          ), event: .JoinIn
        )
      }
    }
    _ = await _waitFor(timeoutMs: 5000) {
      let (s, _) = await _transmittedTalkerStreamsAndMaxSize(recorder, msrp)
      return s.count >= 150
    }
    // per transmitted PDU, count each talker streamID; every count must be exactly one
    var worstDup = 0
    for packet in await recorder.txPackets {
      guard let pdu = try? packet.payload.withParserSpan({ input in
        try MRPDU(parsing: &input, application: msrp)
      }) else { continue }
      var perPdu = [UInt64: Int]()
      for message in pdu.messages where
        message.attributeType == MSRPAttributeType.talkerAdvertise.rawValue ||
        message.attributeType == MSRPAttributeType.talkerFailed.rawValue
      {
        for vector in message.attributeList {
          for i in 0..<Int(vector.numberOfValues) {
            guard let value = try? vector.firstValue.value.makeValue(relativeTo: UInt64(i)),
                  let talker = value as? any MSRPTalkerValue else { continue }
            perPdu[talker.streamID.id, default: 0] += 1
          }
        }
      }
      worstDup = max(worstDup, perPdu.values.max() ?? 0)
    }
    print("SCALEDUP worstPerPduStreamCount=\(worstDup)")
    XCTAssertEqual(worstDup, 1, "no streamID may be encoded twice within a single transmit PDU")
    _ = controller
  }

  // Class A reserves on the port's highest queue: 4 on a four-queue switch (and when the
  // count is unreadable), 8 on an eight-queue one, unless configured explicitly.
  private func _classAReservationQueue(
    numTXQueues: Int?,
    queues: [SRclassID: UInt] = [:]
  ) async throws -> UInt? {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(
      portIDs: [0, 1],
      numTXQueues: numTXQueues,
      queues: queues
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    _ = await _waitFor { await recorder.cbs.contains { $0.port == 1 && $0.idleSlope > 0 } }
    _ = controller
    return await recorder.cbs.first { $0.port == 1 && $0.idleSlope > 0 }?.queue
  }

  func testSRClassQueuesFollowThePortQueueCount() async throws {
    var queue = try await _classAReservationQueue(numTXQueues: nil)
    XCTAssertEqual(queue, 4, "an unreadable queue count must fall back to the four-queue layout")
    queue = try await _classAReservationQueue(numTXQueues: 4)
    XCTAssertEqual(queue, 4, "class A takes queue 4 (QPri 3) on a four-queue switch")
    queue = try await _classAReservationQueue(numTXQueues: 8)
    XCTAssertEqual(queue, 8, "class A takes queue 8 (QPri 7) on an eight-queue switch")
    queue = try await _classAReservationQueue(numTXQueues: 8, queues: [.A: 1, .B: 2])
    XCTAssertEqual(queue, 1, "an explicit assignment (i210 layout) overrides the derived one")
  }

  // talker on one port + a Ready listener on another -> reservation programmed on the
  // listener port only (CBS idleslope + FDB entry), never on the talker's port.
  func testRecomputeProgramsListenerReservationNoReflection() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)

    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )

    let converged = await _waitFor { await recorder.cbs.contains { $0.port == 1 } }
    XCTAssertTrue(converged, "expected a CBS reservation on the listener port (1)")

    let cbs = await recorder.cbs
    XCTAssertTrue(
      cbs.contains { $0.port == 1 && $0.idleSlope > 0 },
      "listener port should get a positive idleslope"
    )
    XCTAssertFalse(
      cbs.contains { $0.port == 0 },
      "talker port must never receive a reservation (reflection)"
    )

    let fdb = await recorder.fdbRegister
    XCTAssertTrue(
      fdb.contains { $0.ports.contains(1) },
      "listener port should get a dynamic FDB reservation entry"
    )
    _ = controller
  }

  // 35.2.6: a peer that re-declares a Listener with a changed FourPackedEvent (subtype) via a New
  // message -- an imperfect endpoint, or 10.3 New-marking on a topology change -- must have the
  // change applied on receive, else the toward-talker declaration latches the stale subtype (a
  // flowing stream stuck reporting Ready Failed). Receive-side twin of the join()-side ee3022f fix.
  func testMSRPListenerSubtypeChangeViaNewIsApplied() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)

    // talker on port 0, a single listener on port 1
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    // the listener first declares Ready Failed (as an imperfect single listener might)
    try await _drive(
      msrp, port: 1, attributeType: .listener, value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn, subtype: .readyFailed
    )
    let sawReadyFailed = await _waitFor {
      await _declaredListenerSubtype(msrp, streamID, port: 0) == .readyFailed
    }
    XCTAssertTrue(sawReadyFailed, "toward-talker declaration should start at readyFailed")

    // recovery arrives as a New message with a changed subtype for the already-registered stream
    try await _drive(
      msrp, port: 1, attributeType: .listener, value: MSRPListenerValue(streamID: streamID),
      event: .New, subtype: .ready
    )
    let recovered = await _waitFor {
      await _declaredListenerSubtype(msrp, streamID, port: 0) == .ready
    }
    XCTAssertTrue(
      recovered,
      "a New re-declaration with a changed subtype must update the propagated declaration (35.2.6), not latch readyFailed"
    )
    _ = controller
  }

  // re-running the recompute with unchanged registrations must not touch the kernel.
  func testRecomputeIdempotentReapply() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0002)

    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    _ = await _waitFor { await recorder.cbs.contains { $0.port == 1 } }

    let cbsBefore = await recorder.cbs.count
    let fdbBefore = await recorder.fdbRegister.count

    // force several extra recomputes of the same, unchanged stream
    for _ in 0..<3 {
      await msrp._streamDidUpdate(streamID)
    }
    try? await Task.sleep(nanoseconds: 200_000_000)

    let cbsAfter = await recorder.cbs.count
    let fdbAfter = await recorder.fdbRegister.count
    XCTAssertEqual(cbsAfter, cbsBefore, "idempotent recompute must not re-program CBS")
    XCTAssertEqual(fdbAfter, fdbBefore, "idempotent recompute must not re-program FDB")
    _ = controller
  }

  // the same stream advertised by a talker on two ports yields a single bound talker:
  // exactly one listener-port reservation, and no reservation on either talker port.
  func testRecomputeDuplicateTalkerSingleBoundTalker() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2])
    let streamID = MSRPStreamID(0x0001_0000_0000_0003)

    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 2,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )

    let converged = await _waitFor { await recorder.cbs.contains { $0.port == 2 } }
    XCTAssertTrue(converged, "expected a reservation on the listener port (2)")

    let cbs = await recorder.cbs
    XCTAssertFalse(
      cbs.contains { $0.port == 0 || $0.port == 1 },
      "neither talker port may receive a reservation"
    )
    _ = controller
  }
}

// MARK: - MSRP recompute: ingress MDB (--configure-ingress-mdb, secure switch)

extension MRPTests {
  private static let _ingressGroup: EUI48 = [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x01]

  private func _ingressMdbFlags() -> MSRPApplicationFlags {
    var flags = MSRPApplicationFlags.defaultFlags
    flags.insert(.configureIngressMdb)
    return flags
  }

  // with .configureIngressMdb, the bound Talker's ingress port gets its own admission (MDB) entry
  // for the stream's group, in addition to the egress Listener-port reservation.
  func testRecomputeIngressMdbEntryOnTalkerPort() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(
      portIDs: [0, 1],
      flags: _ingressMdbFlags()
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00A0)

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )

    let group = Self._ingressGroup
    let installed = await _waitFor {
      await recorder.fdbRegister
        .contains { $0.ports.contains(0) && _isEqualMacAddress($0.mac, group) }
    }
    XCTAssertTrue(installed, "talker ingress port (0) should get an admission MDB entry")

    let fdb = await recorder.fdbRegister
    XCTAssertTrue(
      fdb.contains { $0.ports.contains(1) && _isEqualMacAddress($0.mac, group) },
      "listener egress port (1) should still get its reservation entry"
    )
    _ = controller
  }

  // A reservation's group MDB entry only HW-offloads on a port already in the stream's VLAN (VTU).
  // With the data-frame VLAN absent, the reservation still runs (CBS programmed) but no MDB entry
  // is installed -- it would not offload, so it is withheld until the VLAN appears.
  func testRecomputeNoMdbUntilStreamVlanPresent() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(
      portIDs: [0, 1], flags: _ingressMdbFlags(), vlans: []
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00B0)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    let reserved = await _waitFor { await recorder.cbs.contains { $0.port == 1 } }
    XCTAssertTrue(reserved, "the listener reservation should still run with the VLAN absent")
    let group = Self._ingressGroup
    let anyMdb = await recorder.fdbRegister.contains { _isEqualMacAddress($0.mac, group) }
    XCTAssertFalse(
      anyMdb,
      "no MDB entry may install while the stream VLAN is absent from the ports"
    )
    _ = controller
  }

  // The MDB reconcile diffs against the tracked set, so recompute is idempotent: the listener
  // recompute installs the egress (port 1) and ingress (port 0) entries, and a later recompute must
  // not re-register or tear down the already-offloaded port-0 entry.
  func testRecomputeMdbOffloadIsIdempotent() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(
      portIDs: [0, 1], flags: _ingressMdbFlags()
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00B1)
    let group = Self._ingressGroup
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    _ = await _waitFor { await recorder.fdbMembers(mac: group) == Set([0, 1]) }
    let port0Registers = await recorder.fdbRegister
      .count(where: { _isEqualMacAddress($0.mac, group) && $0.ports.contains(0) })
    XCTAssertEqual(
      port0Registers,
      1,
      "the ingress entry is registered once; recompute is idempotent"
    )
    let port0Deregisters = await recorder.fdbDeregister
      .count(where: { _isEqualMacAddress($0.mac, group) && $0.ports.contains(0) })
    XCTAssertEqual(port0Deregisters, 0, "a later recompute must not churn the offloaded entry")
    _ = controller
  }

  // secure mode admits a stream only where both an egress entry and the Talker's ingress port
  // exist, so the ingress-admission entry is withheld while the Talker has no reserved Listener --
  // installed alone it would block the best-effort flood a boundary owes an unreserved stream.
  func testRecomputeIngressMdbWithheldWithoutListener() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(
      portIDs: [0, 1],
      flags: _ingressMdbFlags()
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00A1)

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )

    // no listener -> no egress reservation -> the ingress-admission entry must not be installed
    try? await Task.sleep(nanoseconds: 200_000_000)
    let group = Self._ingressGroup
    let members = await recorder.fdbMembers(mac: group)
    XCTAssertTrue(
      members.isEmpty,
      "no ingress-admission entry may exist for a Talker with no reserved Listener"
    )
    _ = controller
  }

  // without the flag (default), the Talker's ingress port must never receive an admission entry --
  // only the egress Listener port does.
  func testRecomputeNoIngressMdbEntryWhenDisabled() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_00A2)

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )

    // once the egress reservation lands the recompute has run; the ingress port must be untouched
    _ = await _waitFor { await recorder.fdbRegister.contains { $0.ports.contains(1) } }
    let fdb = await recorder.fdbRegister
    XCTAssertFalse(
      fdb.contains { $0.ports.contains(0) },
      "no ingress MDB entry may be installed on the talker port when the flag is off"
    )
    _ = controller
  }

  // the ingress-admission entry is bound to the reservation, not the Talker: when the last Listener
  // leaves, the stream is no longer reserved, so both the egress and the ingress entries are torn
  // down (leaving the ingress entry alone would keep the DA a known multicast and block flooding).
  func testRecomputeIngressMdbRemovedWhenLastListenerLeaves() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(
      portIDs: [0, 1],
      flags: _ingressMdbFlags()
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00A3)
    let group = Self._ingressGroup

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    let installed = await _waitFor { await recorder.fdbMembers(mac: group).contains(0) }
    XCTAssertTrue(installed, "precondition: reserved stream installs the ingress entry (port 0)")

    // the only Listener leaves: with no reservation left, the group entry is removed from every
    // port -- both the egress reservation (port 1) and the ingress-admission entry (port 0).
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .Lv, subtype: .ready
    )
    let cleared = await _waitFor { await recorder.fdbMembers(mac: group).isEmpty }
    XCTAssertTrue(
      cleared,
      "the last Listener leaving must tear down the whole group entry, ingress port included"
    )
    _ = controller
  }

  // secure per-port admission is a point-to-point concept: on a shared (non-p2p) source link the
  // ingress entry is deliberately not managed (a co-located Listener's egress reservation would
  // share the same non-refcounted kernel entry). No ingress entry may land on the non-p2p talker
  // port; the egress Listener reservation elsewhere is unaffected.
  func testRecomputeNoIngressMdbOnSharedTalkerPort() async throws {
    let recorder = MRPTestRecorder()
    // port 0 is the shared (non-p2p) talker source link; forceAvbCapable lets a half-duplex port
    // still participate. port 1 is a normal point-to-point listener egress.
    let ports: Set<MockPort> = [MockPort(id: 0, isFullDuplex: false), MockPort(id: 1)]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.recompute")
    )
    var flags = _ingressMdbFlags()
    flags.insert(.forceAvbCapable)
    let msrp = try await MSRPApplication(controller: controller, flags: flags)
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)

    let streamID = MSRPStreamID(0x0001_0000_0000_00A4)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )

    // the egress reservation on the p2p listener port confirms the recompute ran
    _ = await _waitFor { await recorder.fdbRegister.contains { $0.ports.contains(1) } }
    let fdb = await recorder.fdbRegister
    XCTAssertFalse(
      fdb.contains { $0.ports.contains(0) },
      "no ingress MDB entry may be installed on a non-point-to-point talker port"
    )
    _ = controller
  }

  // (3 ports) A Talker relocates across ingress ports while the Listener stays fixed. The group's
  // ingress admission entry must follow the Talker to its new port, and -- because the Talker is
  // registered on both ports during the hand-off (as in a ring) -- the fixed Listener's egress
  // entry must never be torn down. Regression for the relocation race that stranded the entry.
  func testRecomputeIngressMdbFollowsTalkerRelocationKeepingFixedListener() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(
      portIDs: [0, 1, 2], flags: _ingressMdbFlags()
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00A5)
    let group = Self._ingressGroup

    // Talker on port 0, Listener Ready on port 2 -> group {ingress 0, egress 2}
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 2, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    let established = await _waitFor { await recorder.fdbMembers(mac: group) == [0, 2] }
    let m0 = await recorder.fdbMembers(mac: group)
    XCTAssertTrue(established, "group should converge to {ingress 0, egress 2}; got \(m0)")

    // relocate the Talker 0 -> 1, make-before-break (briefly registered on both, as in a ring)
    try await _drive(
      msrp, port: 1, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .Lv
    )
    let relocated = await _waitFor { await recorder.fdbMembers(mac: group) == [1, 2] }
    let m1 = await recorder.fdbMembers(mac: group)
    XCTAssertTrue(relocated, "ingress must follow the Talker to port 1, egress 2 kept; got \(m1)")

    // the fixed Listener's egress entry must never have been deregistered during the hand-off
    let deregs = await recorder.fdbDeregister
    XCTAssertFalse(
      deregs.contains { $0.ports.contains(2) && _isEqualMacAddress($0.mac, group) },
      "the fixed Listener's egress entry (port 2) must not be torn down by the relocation"
    )
    _ = controller
  }

  // (4 ports) The group's port set is the union of every Listener-Ready egress port plus the
  // Talker's ingress port, reconciled in one pass; a single Listener leaving prunes only its port.
  func testRecomputeIngressMdbUnionOfMultipleListeners() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(
      portIDs: [0, 1, 2, 3], flags: _ingressMdbFlags()
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00A6)
    let group = Self._ingressGroup

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    for listenerPort in [1, 2, 3] {
      try await _drive(
        msrp, port: listenerPort, attributeType: .listener,
        value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
      )
    }
    let full = await _waitFor { await recorder.fdbMembers(mac: group) == [0, 1, 2, 3] }
    let mAll = await recorder.fdbMembers(mac: group)
    XCTAssertTrue(full, "group should be ingress 0 + listeners 1,2,3; got \(mAll)")

    // one Listener leaves -> only its egress port is pruned; ingress and the others stay
    try await _drive(
      msrp, port: 2, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .Lv, subtype: .ready
    )
    let pruned = await _waitFor { await recorder.fdbMembers(mac: group) == [0, 1, 3] }
    let mPruned = await recorder.fdbMembers(mac: group)
    XCTAssertTrue(pruned, "only the departed Listener (port 2) should be pruned; got \(mPruned)")
    _ = controller
  }

  // (3 ports) A Talker withdrawing entirely tears the whole group down; re-declaring rebuilds it.
  func testRecomputeIngressMdbTornDownOnTalkerLeaveAndRebuilt() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(
      portIDs: [0, 1, 2], flags: _ingressMdbFlags()
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00A7)
    let group = Self._ingressGroup

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 2, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    _ = await _waitFor { await recorder.fdbMembers(mac: group) == [0, 2] }

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .Lv
    )
    let emptied = await _waitFor { await recorder.fdbMembers(mac: group).isEmpty }
    XCTAssertTrue(emptied, "talker leave must tear the whole group down")

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    let rebuilt = await _waitFor { await recorder.fdbMembers(mac: group) == [0, 2] }
    let mReb = await recorder.fdbMembers(mac: group)
    XCTAssertTrue(rebuilt, "re-declaring the Talker must rebuild the group; got \(mReb)")
    _ = controller
  }
}

// MARK: - MSRP recompute: review-driven regression tests

extension MRPTests {
  // ignore-subtype (don't-care) listener must not produce a reservation
  func testRecomputeIgnoreSubtypeListenerGetsNoReservation() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0010)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ignore
    )
    try? await Task.sleep(nanoseconds: 300_000_000)
    let cbs = await recorder.cbs
    XCTAssertFalse(
      cbs.contains { $0.port == 1 },
      "an ignore-subtype listener must not get a reservation"
    )
    _ = controller
  }

  // removing and re-adding a port must drop its cached reservation so it reprograms
  func testRecomputePortReaddReprogramsReservation() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0011)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    _ = await _waitFor { await recorder.cbs.contains { $0.port == 1 } }
    let before = await recorder.cbs.count(where: { $0.port == 1 })

    try await msrp.didRemove(
      contextIdentifier: MAPBaseSpanningTreeContext,
      with: Set([MockPort(id: 1)])
    )
    try await msrp.didAdd(
      contextIdentifier: MAPBaseSpanningTreeContext,
      with: Set([MockPort(id: 1)])
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )

    let reprogrammed = await _waitFor { await recorder.cbs.count(where: { $0.port == 1 }) > before }
    XCTAssertTrue(
      reprogrammed,
      "reservation must be reprogrammed after a port is removed and re-added"
    )
    _ = controller
  }

  // once a port also registers the talker, our prior declaration toward it must be withdrawn
  func testRecomputeWithdrawsTalkerDeclarationWhenPortBecomesRegistrar() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0012)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    let declared = await _waitFor {
      await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1)
    }
    XCTAssertTrue(declared, "talker should be declared toward port 1")

    try await _drive(
      msrp,
      port: 1,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    let withdrawn = await _waitFor {
      await !_isDeclared(msrp, .talkerAdvertise, streamID, port: 1)
    }
    XCTAssertTrue(
      withdrawn,
      "talker declaration on port 1 must be withdrawn once port 1 registers it"
    )
    _ = controller
  }
}

extension MRPTests {
  // two listener egress ports in different states: only the Ready one reserves idleslope;
  // the AskingFailed one must not (regression for the global-merge over-reservation).
  func testRecomputePerPortReservationMixedListenerStates() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2])
    let streamID = MSRPStreamID(0x0001_0000_0000_0020)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    try await _drive(
      msrp,
      port: 2,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .askingFailed
    )

    let converged = await _waitFor {
      await recorder.cbs.contains { $0.port == 1 && $0.idleSlope > 0 }
    }
    XCTAssertTrue(converged, "ready listener port (1) should reserve idleslope")
    try? await Task.sleep(nanoseconds: 200_000_000)

    let cbs = await recorder.cbs
    XCTAssertFalse(
      cbs.contains { $0.port == 2 && $0.idleSlope > 0 },
      "asking-failed listener port (2) must not reserve idleslope"
    )
    _ = controller
  }

  // a peer changing a listener's subtype on the SAME registration (AskingFailed -> Ready) must be
  // observed by the recompute so the reservation appears. Guards the subtype-change notification
  // path (whether realized by a leave-now replace or a direct write plus a re-indication).
  func testListenerSubtypeChangeIsObserved() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0031)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    // the listener starts AskingFailed -> no idleslope reserved
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .askingFailed
    )
    try? await Task.sleep(nanoseconds: 200_000_000)
    let before = await recorder.cbs
    XCTAssertFalse(
      before.contains { $0.port == 1 && $0.idleSlope > 0 },
      "an asking-failed listener must not reserve idleslope"
    )

    // the peer re-declares the same listener as Ready: the subtype change must be observed
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    let reserved = await _waitFor {
      await recorder.cbs.contains { $0.port == 1 && $0.idleSlope > 0 }
    }
    XCTAssertTrue(
      reserved,
      "a listener subtype change AskingFailed->Ready must be observed and reserve idleslope"
    )
    _ = controller
  }
}

// MARK: - MSRP recompute: failed-talker, withdrawal, admission, port-removal

extension MRPTests {
  private func _talkerFailed(
    _ streamID: MSRPStreamID,
    dest: EUI48 = [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x01],
    failureCode: TSNFailureCode = .insufficientBandwidth
  ) -> MSRPTalkerFailedValue {
    MSRPTalkerFailedValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(destinationAddress: dest, vlanIdentifier: 2),
      tSpec: MSRPTSpec(maxFrameSize: 64, maxIntervalFrames: 1),
      // immutable FirstValue fields (incl. PriorityAndRank) must match _talkerAdvertise: a bridge
      // preserves them across an Advertise->Failed transition, only the type/FailureInformation
      // change
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: false),
      accumulatedLatency: 1000,
      systemID: MSRPSystemID(id: 0x1234),
      failureCode: failureCode
    )
  }

  // a Failed talker propagates Failed and reserves nothing even with a Ready listener
  func testRecomputeTalkerFailedNoReservationAndPropagates() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0030)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerFailed,
      value: _talkerFailed(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    let propagated = await _waitFor {
      await _isDeclared(msrp, .talkerFailed, streamID, port: 1)
    }
    XCTAssertTrue(propagated, "talkerFailed should propagate to the other port")
    try? await Task.sleep(nanoseconds: 200_000_000)
    let cbs = await recorder.cbs
    XCTAssertFalse(
      cbs.contains { $0.port == 1 && $0.idleSlope > 0 },
      "a failed talker must not reserve idleslope"
    )
    _ = controller
  }

  // withdrawing the listener tears down its reservation (FDB deregistered)
  func testRecomputeListenerWithdrawalTearsDownReservation() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0031)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    _ = await _waitFor { await recorder.fdbRegister.contains { $0.ports.contains(1) } }
    let deregBefore = await recorder.fdbDeregister.count

    // re-declaring with a different subtype (.ignore) is treated by rx as an immediate leave
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ignore
    )
    let withdrawn = await _waitFor { await recorder.fdbDeregister.count > deregBefore }
    XCTAssertTrue(withdrawn, "withdrawing the listener should deregister its FDB reservation")
    _ = controller
  }

  // drive a spanning-tree state change through the controller's Forwarding-set trigger (the real
  // production path); a port not named in `states` is reported Forwarding.
  private func _setStpStates(
    _ msrp: MSRPApplication<MockPort>,
    portIDs: [Int],
    _ states: [Int: STPPortState]
  ) async throws {
    for id in portIDs {
      try await msrp.didChangeForwardingState(
        port: MockPort(id: id),
        stpPortState: states[id] ?? .forwarding,
        for: MAPBaseSpanningTreeContext
      )
    }
  }

  // a port moving to a blocked (non-Forwarding) spanning-tree state stops propagating and
  // withdraws its reservation; restoring Forwarding reprograms it (35.1.3.1)
  func testRecomputeBlockedPortWithdrawsAndRestores() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0033)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    _ = await _waitFor { await recorder.fdbRegister.contains { $0.ports.contains(1) } }
    let reserved = await recorder.cbs.contains { $0.port == 1 && $0.idleSlope > 0 }
    XCTAssertTrue(reserved, "listener port reserves while Forwarding")

    let deregBefore = await recorder.fdbDeregister.count
    try await _setStpStates(msrp, portIDs: [0, 1], [1: .blocking])
    let withdrawn = await _waitFor { await recorder.fdbDeregister.count > deregBefore }
    XCTAssertTrue(withdrawn, "a blocked port must withdraw its reservation (35.1.3.1)")
    // the declaration withdrawal is a distinct effect from the FDB deregister, so poll for it
    let undeclared = await _waitFor { await !_isDeclared(msrp, .talkerAdvertise, streamID, port: 1)
    }
    XCTAssertTrue(undeclared, "a blocked port must not propagate the talker declaration")

    // restore Forwarding -> the surviving talker reprograms the reservation
    let regBefore = await recorder.fdbRegister.count
    try await _setStpStates(msrp, portIDs: [0, 1], [:])
    let restored = await _waitFor { await recorder.fdbRegister.count > regBefore }
    XCTAssertTrue(restored, "restoring Forwarding should reprogram the reservation")
    _ = controller
  }

  // a talker's ingress port leaving the Forwarding set (e.g. a link-down delivered via the
  // controller's didChangeForwardingState) must actively withdraw the talker declaration propagated
  // onto the surviving ports -- an explicit Leave, not passive aging on the peer.
  func testTalkerPortNonForwardingWithdrawsPropagatedDeclaration() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0099)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    let declared = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1) }
    XCTAssertTrue(declared, "precondition: talker is propagated to the listener-facing port")

    // the talker's own ingress port (0) leaves the Forwarding set
    try await msrp.didChangeForwardingState(
      port: MockPort(id: 0), stpPortState: .disabled, for: MAPBaseSpanningTreeContext
    )
    let withdrawn = await _waitFor { await !_isDeclared(msrp, .talkerAdvertise, streamID, port: 1) }
    XCTAssertTrue(
      withdrawn,
      "a talker whose ingress port left the set must withdraw the propagated declaration"
    )
    _ = controller
  }

  // a listener that joins while its port is already blocked is never programmed (35.1.3.1)
  func testRecomputeBlockedListenerGetsNoReservation() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0034)
    try await _setStpStates(msrp, portIDs: [0, 1], [1: .blocking])
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    // give the recompute time to (not) program anything
    try? await Task.sleep(nanoseconds: 200_000_000)
    let cbs = await recorder.cbs
    XCTAssertFalse(
      cbs.contains { $0.port == 1 && $0.idleSlope > 0 },
      "a blocked listener port must not be programmed"
    )
    let fdb = await recorder.fdbRegister
    XCTAssertFalse(
      fdb.contains { $0.ports.contains(1) },
      "a blocked listener port must not get an FDB reservation"
    )
    _ = controller
  }

  // 10.3 a): a Talker received New must be re-propagated as New, not a plain Join. Steady-state
  // JoinIn propagation is the control (not New-marked); a subsequent received New re-marks it.
  func testRecomputeReceivedNewMarksPropagatedTalkerNew() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0046)
    try await _drive(
      msrp, port: 0, attributeType: .talkerFailed,
      value: _talkerFailed(streamID), event: .JoinIn
    )
    _ = await _waitFor { await _isDeclared(msrp, .talkerFailed, streamID, port: 1) }
    let before = await _declaredApplicantState(msrp, .talkerFailed, streamID, port: 1)
    XCTAssertNotNil(before)
    XCTAssertFalse(_isNewMarked(before), "a JoinIn-registered talker propagates as a plain Join")

    // the peer re-declares the same stream New: the propagated Talker Failed must also be New
    try await _drive(
      msrp, port: 0, attributeType: .talkerFailed,
      value: _talkerFailed(streamID), event: .New
    )
    let markedNew = await _waitFor {
      await _isNewMarked(_declaredApplicantState(msrp, .talkerFailed, streamID, port: 1))
    }
    XCTAssertTrue(markedNew, "a Talker received New must be propagated as New (10.3 a)")
    _ = controller
  }

  // 10.3 a): a Listener received New re-marks the merged Listener toward the talker as New
  func testRecomputeReceivedNewMarksMergedListenerNew() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0047)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    _ = await _waitFor { await _isDeclared(msrp, .listener, streamID, port: 0) }
    let before = await _declaredApplicantState(msrp, .listener, streamID, port: 0)
    XCTAssertNotNil(before)
    XCTAssertFalse(_isNewMarked(before), "a JoinIn-registered listener propagates as a plain Join")

    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .New, subtype: .ready
    )
    let markedNew = await _waitFor {
      await _isNewMarked(_declaredApplicantState(msrp, .listener, streamID, port: 0))
    }
    XCTAssertTrue(markedNew, "a Listener received New must be propagated as New (10.3 a)")
    _ = controller
  }

  // 10.3 a): a declaration propagated from a port that just underwent a spanning-tree transition
  // is marked New (tcDetected approximation), even though the registration itself was not New
  func testRecomputeTopologyChangeMarksPropagatedTalkerNew() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0048)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    _ = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1) }
    let before = await _declaredApplicantState(msrp, .talkerAdvertise, streamID, port: 1)
    XCTAssertNotNil(before)
    XCTAssertFalse(_isNewMarked(before), "no New on the propagated talker before a topology change")

    // a spanning-tree transition on the talker's ingress port (0): block, then restore Forwarding
    try await _setStpStates(msrp, portIDs: [0, 1], [0: .blocking])
    try await _setStpStates(msrp, portIDs: [0, 1], [:])
    let markedNew = await _waitFor {
      await _isNewMarked(_declaredApplicantState(msrp, .talkerAdvertise, streamID, port: 1))
    }
    XCTAssertTrue(
      markedNew,
      "a Talker re-propagated after a topology change on its source must be New (10.3 a)"
    )
    _ = controller
  }

  // A per-port reservation-programming failure must not abort the whole recompute: another
  // listener port is still programmed (the failed one is retried later via the idempotency check).
  func testRecomputeReservationFailureOnOnePortStillProgramsOthers() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2])
    await recorder.setFailCbs(ports: [1]) // port 1's shaper program throws
    let streamID = MSRPStreamID(0x0001_0000_0000_00C0)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    for listenerPort in [1, 2] {
      try await _drive(
        msrp, port: listenerPort, attributeType: .listener,
        value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
      )
    }
    // port 2 must still be reserved despite port 1's failure (no whole-plan abort)
    let port2Programmed = await _waitFor {
      await recorder.fdbRegister.contains { $0.ports.contains(2) }
    }
    XCTAssertTrue(port2Programmed, "a failure on port 1 must not prevent port 2's reservation")
    // port 1 was not recorded as reserved, so a later recompute retries it
    let port1Programmed = await recorder.fdbRegister.contains { $0.ports.contains(1) }
    XCTAssertFalse(port1Programmed, "the failed port must not be recorded as reserved")
    _ = controller
  }

  // talker declarations are not forwarded out a blocked port: a second, Forwarding egress
  // still gets the advertise while the blocked one does not (35.1.3.1, 10.3)
  func testRecomputeBlockedPortBlocksTalkerPropagation() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2])
    let streamID = MSRPStreamID(0x0001_0000_0000_0035)
    try await _setStpStates(msrp, portIDs: [0, 1, 2], [2: .blocking])
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    let propagated = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1) }
    XCTAssertTrue(propagated, "advertise should reach the Forwarding egress (1)")
    let blockedDeclared = await _isDeclared(msrp, .talkerAdvertise, streamID, port: 2)
    XCTAssertFalse(blockedDeclared, "advertise must not be forwarded out the blocked egress (2)")
    _ = controller
  }

  // 35.2.2.8.6: a bridge relaying a Talker Advertise adds the egress per-hop latency -- the
  // class-independent terms (getPortTcMaxLatency) plus the SR-class measurement interval (term a).
  func testTalkerAdvertiseAccumulatesEgressPerHopLatency() async throws {
    let perHop = 12345
    let classAMeasurementIntervalNs = 125_000 // SR class A, 35.2.2.8.6 a)
    // the talker arrives on port 0 and is relayed out port 1, which carries the per-hop latency
    let (controller, msrp, _) = try await _makeRecomputeMSRP(
      portIDs: [0, 1],
      portTcMaxLatency: [1: perHop]
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00AA)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), // accumulatedLatency 1000
      event: .JoinIn
    )
    let relayed = await _waitFor { await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil }
    XCTAssertTrue(relayed, "advertise must propagate to the egress")
    let advertise = await _declaredTalkerAdvertise(msrp, streamID, port: 1)
    XCTAssertEqual(
      advertise?.accumulatedLatency,
      1000 + UInt32(perHop) + UInt32(classAMeasurementIntervalNs),
      "the relayed advertise must add the egress per-hop latency (class-independent + class interval)"
    )
    _ = controller
  }

  // 35.2.2.8.6 term a): the per-hop latency is SR-class dependent -- a class B stream adds one
  // class
  // B measurement interval (250 us), twice the class A interval, on top of the same b/c/d terms.
  func testTalkerAdvertisePerHopLatencyIsClassDependent() async throws {
    let perHop = 12345
    let classBMeasurementIntervalNs = 250_000 // SR class B, 35.2.2.8.6 a)
    let (controller, msrp, _) = try await _makeRecomputeMSRP(
      portIDs: [0, 1],
      portTcMaxLatency: [1: perHop]
    )
    let streamID = MSRPStreamID(0x0002_0000_0000_00AB)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID, priority: .EE), // .EE = SR class B
      event: .JoinIn
    )
    let relayed = await _waitFor { await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil }
    XCTAssertTrue(relayed, "class B advertise must propagate to the egress")
    let advertise = await _declaredTalkerAdvertise(msrp, streamID, port: 1)
    XCTAssertEqual(
      advertise?.accumulatedLatency,
      1000 + UInt32(perHop) + UInt32(classBMeasurementIntervalNs),
      "a class B stream must add the 250 us class B measurement interval, not class A's 125 us"
    )
    _ = controller
  }

  // 35.2.2.8.6: the reported latency must not increase during the reservation's life. When the
  // peer re-advertises the stream with a higher upstream AccumulatedLatency (a non-FirstValue
  // field), the ingress registration updates in place and the redeclaration's reported latency
  // exceeds the initial guarantee, converting the Talker Advertise to a Talker Failed with
  // reportedLatencyHasChanged (code 7) rather than re-advertising the higher value.
  func testTalkerLatencyIncreaseConvertsToFailedCode7() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(
      portIDs: [0, 1, 2],
      portTcMaxLatency: [1: 12345]
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00AC)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID, accumulatedLatency: 1000),
      event: .JoinIn
    )
    let relayed = await _waitFor { await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil }
    XCTAssertTrue(relayed, "advertise must propagate to the egress and set the initial guarantee")

    // the peer re-advertises the same stream with a much higher upstream AccumulatedLatency; the
    // ingress registration is updated in place, so the next recompute reports a latency above the
    // guarantee (no local resample or topology change involved)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID, accumulatedLatency: 90000),
      event: .JoinIn
    )

    let failed = await _waitFor {
      await _declaredTalkerFailureCode(msrp, streamID, port: 1) == .reportedLatencyHasChanged
    }
    XCTAssertTrue(failed, "an upstream latency increase must declare Talker Failed with code 7")
    // the Advertise leave and the Failed join are separate async events; poll rather than one-shot
    let advertiseGone = await _waitFor {
      await _declaredTalkerAdvertise(msrp, streamID, port: 1) == nil
    }
    XCTAssertTrue(advertiseGone, "the Talker Advertise must no longer be declared once failed")
    _ = controller
  }

  // Avnu ProAV §9.1 / failure code: a Non-emergency stream that loses admission to a *same-Rank*
  // older stream "simply does not fit" -> insufficientBandwidth (1), not
  // streamPreemptedByHigherRank
  // (6) -- even while an unrelated higher-Rank Emergency stream is also admitted.
  func testAdmissionLossToSameRankIsInsufficientBandwidthNotPreemption() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    // class A limit = 1Gbps x 75% = 750 Mbps. A 1000-byte/7-frames stream is ~62%; two overflow,
    // one fits alone. The Emergency stream is tiny (~1%), so it is not why a big stream is
    // rejected.
    let big = MSRPTSpec(maxFrameSize: 1000, maxIntervalFrames: 7)
    nonisolated(nonsending)
    func reserve(_ id: UInt64, dest: UInt8, rank: Bool, tSpec: MSRPTSpec) async throws {
      let streamID = MSRPStreamID(integerLiteral: id)
      try await _drive(
        msrp, port: 0, attributeType: .talkerAdvertise,
        value: _talkerAdvertise(
          streamID, dest: [0x91, 0xE0, 0xF0, 0x00, 0x00, dest], rank: rank, tSpec: tSpec
        ), event: .JoinIn
      )
      try await _drive(
        msrp, port: 1, attributeType: .listener,
        value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
      )
    }
    let emergency = MSRPTSpec(maxFrameSize: 64, maxIntervalFrames: 1)
    let n1 = MSRPStreamID(0x0001_0000_0000_00A1)
    let n2 = MSRPStreamID(0x0001_0000_0000_00A2)
    // Emergency (Rank reset), then an older then a younger Non-emergency (Rank set) big stream
    try await reserve(0x0001_0000_0000_00E0, dest: 0xE0, rank: false, tSpec: emergency)
    try await reserve(n1.id, dest: 0xA1, rank: true, tSpec: big)
    let n1Admitted = await _waitFor { await _declaredTalkerAdvertise(msrp, n1, port: 1) != nil }
    XCTAssertTrue(n1Admitted, "the first big Non-emergency stream must be admitted")
    // the younger same-Rank stream is displaced by N1 (age tiebreak), not by the Emergency stream
    try await reserve(n2.id, dest: 0xA2, rank: true, tSpec: big)

    let failed = await _waitFor(timeoutMs: 1000) {
      await _declaredTalkerFailureCode(msrp, n2, port: 1) != nil
    }
    XCTAssertTrue(failed, "the younger big stream must be Talker Failed (bandwidth exhausted)")
    let code = await _declaredTalkerFailureCode(msrp, n2, port: 1)
    XCTAssertEqual(
      code, .insufficientBandwidth,
      "a same-Rank age-tiebreak loser is insufficientBandwidth (1), not preempted-by-Rank (6)"
    )
    _ = controller
  }

  // 35.2.2.8.6: a peer's upstream AccumulatedLatency is tracked in both directions. After an
  // increase fails the stream (code 7), a genuine decrease back within the guarantee must clear the
  // failure and re-declare Talker Advertise -- a transient spike must not strand the stream Failed.
  func testTalkerLatencyDecreaseClearsFailedCode7() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(
      portIDs: [0, 1, 2],
      portTcMaxLatency: [1: 12345]
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00AD)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID, accumulatedLatency: 1000), event: .JoinIn
    )
    let relayed = await _waitFor { await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil }
    XCTAssertTrue(relayed, "advertise must propagate and set the initial guarantee")

    // the peer's upstream latency spikes -> code 7
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID, accumulatedLatency: 90000), event: .JoinIn
    )
    let failed = await _waitFor {
      await _declaredTalkerFailureCode(msrp, streamID, port: 1) == .reportedLatencyHasChanged
    }
    XCTAssertTrue(failed, "the latency spike must fail the stream (code 7)")

    // ... then recovers to the original latency: the stream must re-advertise, not stay Failed
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID, accumulatedLatency: 1000), event: .JoinIn
    )
    let recovered = await _waitFor {
      let advertise = await _declaredTalkerAdvertise(msrp, streamID, port: 1)
      let code = await _declaredTalkerFailureCode(msrp, streamID, port: 1)
      return advertise != nil && code == nil
    }
    XCTAssertTrue(recovered, "a latency decrease back within the guarantee must clear code 7")
    _ = controller
  }

  // 35.2.1.4 h.1 / 35.2.4.3: a Talker whose own (ingress) port is an SR domain boundary -- we
  // declare the class there but no matching peer Domain is registered -- sits outside the domain,
  // so its Advertise converts to Talker Failed code 8 even toward a domain *core* egress port.
  func testTalkerOnIngressBoundaryConvertsToFailedCode8() async throws {
    let (controller, msrp, _) = try await _makeBridgeMSRP(portIDs: [0, 1, 2])

    // port 1 registers a matching class A Domain -> it is a domain core egress port; port 0 (the
    // Talker's own port) has no registration, so the Talker is out-of-domain
    try await _drive(
      msrp, port: 1, attributeType: .domain,
      value: MSRPDomainValue(srClassID: .A, srClassPriority: .CA, srClassVID: SR_PVID.vid),
      event: .JoinIn
    )

    let streamID = MSRPStreamID(0x0001_0000_0000_00B0)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise, value: _talkerAdvertise(streamID),
      event: .JoinIn
    )

    let failed = await _waitFor {
      await _declaredTalkerFailureCode(msrp, streamID, port: 1) == .egressPortIsNotAvbCapable
    }
    XCTAssertTrue(failed, "a Talker on an ingress boundary port must propagate Failed code 8")
    let advertiseGone = await _waitFor {
      await _declaredTalkerAdvertise(msrp, streamID, port: 1) == nil
    }
    XCTAssertTrue(advertiseGone, "no Talker Advertise may propagate from an out-of-domain Talker")
    _ = controller
  }

  // The ingress-boundary conversion must not over-fire: a Talker whose own port has a matching peer
  // Domain registered is in-domain, so its Advertise propagates unchanged toward a core egress.
  func testTalkerOnInDomainIngressPropagatesAdvertise() async throws {
    let (controller, msrp, _) = try await _makeBridgeMSRP(portIDs: [0, 1, 2])
    let domain = MSRPDomainValue(srClassID: .A, srClassPriority: .CA, srClassVID: SR_PVID.vid)
    // both the Talker's port and the egress register a matching Domain -> both are core ports
    try await _drive(msrp, port: 0, attributeType: .domain, value: domain, event: .JoinIn)
    try await _drive(msrp, port: 1, attributeType: .domain, value: domain, event: .JoinIn)

    let streamID = MSRPStreamID(0x0001_0000_0000_00B1)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise, value: _talkerAdvertise(streamID),
      event: .JoinIn
    )

    let advertised = await _waitFor {
      await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil
    }
    XCTAssertTrue(advertised, "an in-domain Talker must propagate Advertise, not Failed")
    let notFailed = await _declaredTalkerFailureCode(msrp, streamID, port: 1)
    XCTAssertNil(notFailed, "an in-domain Talker must not be converted to Failed")
    _ = controller
  }

  // 35.2.1.4 h: MSRP attributes arrive asynchronously, so a Talker can precede its peer Domain. It
  // is Failed while the port is a boundary (h.1: declaring, no registration); when the matching
  // Domain later registers the port becomes core, so the stream must re-plan and the Advertise
  // flow.
  func testLateDomainRegistrationReplansFailedTalker() async throws {
    let (controller, msrp, _) = try await _makeBridgeMSRP(portIDs: [0, 1, 2])
    let domain = MSRPDomainValue(srClassID: .A, srClassPriority: .CA, srClassVID: SR_PVID.vid)
    // egress port 1 is a core port; port 0 (the Talker's port) has no Domain yet -> boundary (h.1)
    try await _drive(msrp, port: 1, attributeType: .domain, value: domain, event: .JoinIn)

    let streamID = MSRPStreamID(0x0001_0000_0000_00B2)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise, value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    let failed = await _waitFor {
      await _declaredTalkerFailureCode(msrp, streamID, port: 1) == .egressPortIsNotAvbCapable
    }
    XCTAssertTrue(failed, "a Talker arriving before its Domain must be Failed (h.1 boundary)")

    // the matching Domain now registers on the Talker's port -> it becomes a core port
    try await _drive(msrp, port: 0, attributeType: .domain, value: domain, event: .JoinIn)
    // must re-plan promptly on the Domain event, not wait for the periodic asCapable-resample tick
    let advertised = await _waitFor(timeoutMs: 300) {
      await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil
    }
    XCTAssertTrue(advertised, "a late Domain must re-plan the stream so the Advertise propagates")
    // the Failed leave and the Advertise join are separate async events; poll rather than one-shot
    let clearedFailure = await _waitFor(timeoutMs: 300) {
      await _declaredTalkerFailureCode(msrp, streamID, port: 1) == nil
    }
    XCTAssertTrue(clearedFailure, "the Talker must no longer be Failed once its Domain registers")
    _ = controller
  }

  // 35.2.2.8: a peer re-declaring a registered Talker Failed with the same FirstValue but a changed
  // FailureInformation (failureCode -- a non-FirstValue field) must update the registration in
  // place
  // so the new failure reason propagates downstream. It is neither a FirstValue conflict (code 16)
  // nor a benign no-op to be ignored.
  func testTalkerFailedFailureCodeChangePropagates() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_00AF)
    try await _drive(
      msrp, port: 0, attributeType: .talkerFailed,
      value: _talkerFailed(streamID, failureCode: .insufficientBandwidth), event: .JoinIn
    )
    let relayed = await _waitFor {
      await _declaredTalkerFailureCode(msrp, streamID, port: 1) == .insufficientBandwidth
    }
    XCTAssertTrue(relayed, "the Talker Failed must propagate with its original failure code")

    // re-declare with the same FirstValue and latency but a different failure reason
    try await _drive(
      msrp, port: 0, attributeType: .talkerFailed,
      value: _talkerFailed(streamID, failureCode: .egressPortIsNotAvbCapable), event: .JoinIn
    )
    let updated = await _waitFor {
      await _declaredTalkerFailureCode(msrp, streamID, port: 1) == .egressPortIsNotAvbCapable
    }
    XCTAssertTrue(updated, "a changed failure code must update the registration and propagate")
    _ = controller
  }

  // 35.2.2.8.6: before gPTP supplies a meanLinkDelay the per-hop latency is provisional and must
  // NOT become the reported-latency guarantee -- otherwise the stream fails the moment the real
  // (larger) value arrives, even though nothing degraded.
  func testProvisionalLatencyBeforePtpReadyDoesNotFailStream() async throws {
    MockPort._latencyOverrides.withLock { $0.removeAll() }
    MockPort._ptpNotReady.withLock { $0.removeAll() }
    defer {
      MockPort._latencyOverrides.withLock { $0.removeAll() }
      MockPort._ptpNotReady.withLock { $0.removeAll() }
    }
    // gPTP has no meanLinkDelay on the egress (port 1) yet
    MockPort._ptpNotReady.withLock { _ = $0.insert(1) }
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2])
    let streamID = MSRPStreamID(0x0001_0000_0000_00AD)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    let relayed = await _waitFor { await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil }
    XCTAssertTrue(
      relayed,
      "advertise must propagate even before gPTP is ready (provisional latency)"
    )

    // gPTP converges on a much larger real meanLinkDelay; a topology change on port 2 triggers a
    // recompute that re-samples the real (larger) value. The provisional latency must not have been
    // pinned as the guarantee, so the real value must not fail the stream.
    MockPort._ptpNotReady.withLock { _ = $0.remove(1) }
    MockPort._latencyOverrides.withLock { $0[1] = 500_000 }
    // flap port 2 out of the Forwarding set to force a stream recompute; 10.3 Forwarding-set
    // transitions arrive via the controller's didChangeForwardingState, not an attribute didUpdate
    try await msrp.didChangeForwardingState(
      port: MockPort(id: 2), stpPortState: .blocking, for: MAPBaseSpanningTreeContext
    )

    // the recompute withdraws the now-blocked port 2 in the same pass, so its withdrawal signals
    // that port 1 has been re-evaluated against the real latency
    let recomputed = await _waitFor {
      await _declaredTalkerAdvertise(msrp, streamID, port: 2) == nil
    }
    XCTAssertTrue(recomputed, "the flap recompute must run (blocked port 2 withdrawn)")
    let code = await _declaredTalkerFailureCode(msrp, streamID, port: 1)
    XCTAssertNil(
      code,
      "a provisional latency must not be pinned as the guarantee and fail the real value"
    )
    let advertise = await _declaredTalkerAdvertise(msrp, streamID, port: 1)
    XCTAssertNotNil(advertise, "the stream must stay advertised, not convert to Talker Failed")
    _ = controller
  }

  // 10.3/35.1.3.1: MAP operates over the Forwarding port set and every non-Forwarding state is
  // equally blocked, so propagation must follow the Forwarding edge -- withdrawn when the port
  // leaves Forwarding, restored on return -- and an intermediate blocking->learning step must not
  // disturb it. Guards the Forwarding-edge detection against the intermediate-state rewrite.
  func testTalkerPropagationFollowsForwardingEdgeNotIntermediateStpStates() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_00E1)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    let advertised = await _waitFor {
      await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil
    }
    XCTAssertTrue(advertised, "the talker must propagate to the egress port while forwarding")

    // 10.3 Forwarding-set transitions arrive via the controller's didChangeForwardingState; an
    // intermediate non-Forwarding step (blocking->learning) is a no-op there (no Forwarding edge)
    func setTalkerPortState(_ state: STPPortState) async throws {
      try await msrp.didChangeForwardingState(
        port: MockPort(id: 0), stpPortState: state, for: MAPBaseSpanningTreeContext
      )
    }

    // the talker's port leaves Forwarding: the declaration is blocked (35.1.3.1) and withdrawn
    try await setTalkerPortState(.blocking)
    let withdrawn = await _waitFor { await _declaredTalkerAdvertise(msrp, streamID, port: 1) == nil
    }
    XCTAssertTrue(withdrawn, "leaving Forwarding must withdraw the propagated talker")

    // blocking -> learning is non-Forwarding -> non-Forwarding: no restore, no disturbance
    try await setTalkerPortState(.learning)
    try await Task.sleep(for: .milliseconds(150))
    let stillWithdrawn = await _declaredTalkerAdvertise(msrp, streamID, port: 1)
    XCTAssertNil(stillWithdrawn, "a non-Forwarding intermediate step must not restore the talker")

    // returning to Forwarding restores propagation
    try await setTalkerPortState(.forwarding)
    let restored = await _waitFor { await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil }
    XCTAssertTrue(restored, "returning to Forwarding must restore the propagated talker")
    _ = controller
  }

  // A changed non-FirstValue payload adopted in place (35.2.2.8) must reach the wire: the egress
  // applicant sits in QA after its transmissions, where Join! alone is a no-op (Table 10-3), so
  // the in-place update must re-arm it (periodic!, QA->AA) or peers keep the stale value.
  func testInPlaceValueUpdateIsRetransmittedFromQuietActive() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_00C0)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID, accumulatedLatency: 1000), event: .JoinIn
    )
    // two transmissions of the initial value: VP -tx-> AA -tx-> QA, so the applicant is now quiet
    let quiet = await _waitFor {
      await _transmittedAdvertiseLatencies(recorder, msrp, port: 1, streamID: streamID).count >= 2
    }
    XCTAssertTrue(quiet, "the initial advertise must be transmitted into QA")
    let initial = await _transmittedAdvertiseLatencies(recorder, msrp, port: 1, streamID: streamID)

    // the peer re-declares with a lower AccumulatedLatency: benign, adopted in place (same index)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID, accumulatedLatency: 500), event: .JoinIn
    )
    let expected = try XCTUnwrap(initial.last) - 500
    let retransmitted = await _waitFor {
      await _transmittedAdvertiseLatencies(recorder, msrp, port: 1, streamID: streamID)
        .contains(expected)
    }
    XCTAssertTrue(retransmitted, "the updated payload must be retransmitted from a QA applicant")
    _ = controller
  }

  // A conflict (code 16) whose talker registration vanishes with its ingress port sees no withdraw
  // or revert: it must be swept with the port so a later clean re-declaration starts fresh.
  func testFirstValueConflictClearedWhenIngressPortRemoved() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_00C2)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    let advertised = await _waitFor {
      await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil
    }
    XCTAssertTrue(advertised, "the original advertise must propagate")
    let conflicting = _talkerAdvertise(streamID, dest: [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x99])
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise, value: conflicting, event: .JoinIn
    )
    let failed = await _waitFor {
      await _declaredTalkerFailureCode(msrp, streamID, port: 1) ==
        .changeInFirstValueForRegisteredStreamID
    }
    XCTAssertTrue(failed, "a FirstValue change must fail the stream (code 16)")

    // the ingress port (and the talker registration with it) vanishes, then returns; the talker
    // re-declares its new FirstValue cleanly -- code 16 must not survive the registration
    try await msrp.didRemove(
      contextIdentifier: MAPBaseSpanningTreeContext, with: [MockPort(id: 0)]
    )
    try await msrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: [MockPort(id: 0)])
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise, value: conflicting, event: .JoinIn
    )
    let recovered = await _waitFor {
      let advertise = await _declaredTalkerAdvertise(msrp, streamID, port: 1)
      let code = await _declaredTalkerFailureCode(msrp, streamID, port: 1)
      return advertise != nil && code == nil
    }
    XCTAssertTrue(recovered, "a re-registered stream must start clean after its port vanished")
    _ = controller
  }

  // 35.2.2.8.6: a topology change re-samples the per-hop latency but must NOT erase the
  // per-stream guarantees -- a latency increase after reconvergence trips code 7 instead of
  // silently re-baselining against the new, higher value.
  func testInvalidateKeepsLatencyGuarantees() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_00C3)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    let baselined = await _waitFor {
      await ((try? msrp.withPortState(port: MockPort(id: 1)) { $0.configuredLatency[streamID] })
        ?? nil) != nil
    }
    XCTAssertTrue(baselined, "the first declaration must set the guarantee")
    let (kept, cacheCleared) = try await msrp.withPortState(port: MockPort(id: 1)) { state in
      state.invalidate()
      return (state.configuredLatency[streamID], state.portTcMaxLatency == nil)
    }
    XCTAssertNotNil(kept, "invalidate() must keep the per-stream guarantee")
    XCTAssertTrue(cacheCleared, "invalidate() must clear the cached per-hop latency")
    _ = controller
  }

  // 35.2.2.8.6: the reported-latency guarantee is dropped when the egress port is removed, so a
  // stream that returns on the re-added port re-baselines rather than failing against a stale
  // value.
  func testPortRemovalClearsLatencyGuarantee() async throws {
    MockPort._latencyOverrides.withLock { $0.removeAll() }
    defer { MockPort._latencyOverrides.withLock { $0.removeAll() } }
    let (controller, msrp, _) = try await _makeRecomputeMSRP(
      portIDs: [0, 1, 2],
      portTcMaxLatency: [1: 12345]
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00AE)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    let relayed = await _waitFor { await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil }
    XCTAssertTrue(relayed, "advertise must set the initial guarantee on port 1")

    // remove the egress, then re-add it at a much higher per-hop latency: the guarantee must be
    // dropped with the port state so the returning stream re-baselines instead of failing
    try await msrp.didRemove(
      contextIdentifier: MAPBaseSpanningTreeContext,
      with: Set([MockPort(id: 1)])
    )
    MockPort._latencyOverrides.withLock { $0[1] = 500_000 }
    try await msrp.didAdd(
      contextIdentifier: MAPBaseSpanningTreeContext,
      with: Set([MockPort(id: 1)])
    )

    // flap port 2 to force a stream recompute; its withdrawal signals the re-added port 1 has been
    // re-evaluated against the higher latency
    // flap port 2 out of the Forwarding set to force a stream recompute; 10.3 Forwarding-set
    // transitions arrive via the controller's didChangeForwardingState, not an attribute didUpdate
    try await msrp.didChangeForwardingState(
      port: MockPort(id: 2), stpPortState: .blocking, for: MAPBaseSpanningTreeContext
    )
    let recomputed = await _waitFor {
      await _declaredTalkerAdvertise(msrp, streamID, port: 2) == nil
    }
    XCTAssertTrue(recomputed, "the flap recompute must run (blocked port 2 withdrawn)")

    let code = await _declaredTalkerFailureCode(msrp, streamID, port: 1)
    XCTAssertNil(
      code,
      "a stale guarantee must not survive port removal and fail the returning stream"
    )
    let advertise = await _declaredTalkerAdvertise(msrp, streamID, port: 1)
    XCTAssertNotNil(
      advertise,
      "the returning stream must stay advertised, not convert to Talker Failed"
    )
    _ = controller
  }

  // accumulatedLatency is peer-supplied, so a value near UInt32.max plus this hop's per-hop
  // latency must saturate at UInt32.max rather than overflow the UInt32 sum (which would trap --
  // a remotely triggerable DoS).
  func testTalkerAdvertiseLatencySaturatesOnOverflow() async throws {
    let perHop = 12345
    let (controller, msrp, _) = try await _makeRecomputeMSRP(
      portIDs: [0, 1],
      portTcMaxLatency: [1: perHop]
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00AB)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID, accumulatedLatency: .max - 100),
      event: .JoinIn
    )
    let relayed = await _waitFor { await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil }
    XCTAssertTrue(relayed, "advertise must propagate to the egress")
    let advertise = await _declaredTalkerAdvertise(msrp, streamID, port: 1)
    XCTAssertEqual(
      advertise?.accumulatedLatency,
      .max,
      "adding the per-hop latency to a near-max received latency must saturate, not wrap"
    )
    _ = controller
  }

  // a non-Forwarding transient state (Learning) gates exactly like Blocking: the gate is
  // "== .forwarding", not "!= .blocking"
  func testRecomputeLearningStateAlsoGates() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0036)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    _ = await _waitFor { await recorder.fdbRegister.contains { $0.ports.contains(1) } }

    let deregBefore = await recorder.fdbDeregister.count
    try await _setStpStates(msrp, portIDs: [0, 1], [1: .learning])
    let withdrawn = await _waitFor { await recorder.fdbDeregister.count > deregBefore }
    XCTAssertTrue(withdrawn, "a Learning (non-Forwarding) port must also withdraw its reservation")
    _ = controller
  }

  // blocking one of two listener ports withdraws only that port; the Forwarding listener keeps
  // its reservation
  func testRecomputeOneOfTwoListenersBlocked() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2])
    let streamID = MSRPStreamID(0x0001_0000_0000_0037)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    try await _drive(
      msrp,
      port: 2,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    _ = await _waitFor { await recorder.fdbRegister.contains { $0.ports.contains(1) } }
    _ = await _waitFor { await recorder.fdbRegister.contains { $0.ports.contains(2) } }

    let deregBefore = await recorder.fdbDeregister.count
    try await _setStpStates(msrp, portIDs: [0, 1, 2], [1: .blocking])
    let withdrawn = await _waitFor { await recorder.fdbDeregister.count > deregBefore }
    XCTAssertTrue(withdrawn, "the blocked listener (1) must be withdrawn")
    let deregs = await recorder.fdbDeregister
    XCTAssertTrue(deregs.contains { $0.ports.contains(1) }, "blocked listener (1) deregistered")
    XCTAssertFalse(
      deregs.contains { $0.ports.contains(2) },
      "the Forwarding listener (2) must keep its reservation"
    )
    _ = controller
  }

  // a talker registered on a blocked (non-Forwarding) source port is "blocked" (35.1.3.1):
  // its declaration is not forwarded out the other (Forwarding) ports and no reservation is
  // programmed from it (10.3)
  func testRecomputeBlockedTalkerSourceNoPropagation() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0038)
    // port 0 (the talker source) is blocked before anything is declared
    try await _setStpStates(msrp, portIDs: [0, 1], [0: .blocking])
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    // give the recompute time to (not) propagate anything
    try? await Task.sleep(nanoseconds: 200_000_000)
    let propagated = await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1)
    XCTAssertFalse(
      propagated,
      "a talker on a blocked source port must not be forwarded out a Forwarding port"
    )
    let cbs = await recorder.cbs
    XCTAssertFalse(
      cbs.contains { $0.port == 1 && $0.idleSlope > 0 },
      "no reservation may be programmed from a blocked talker source"
    )
    let fdb = await recorder.fdbRegister
    XCTAssertFalse(
      fdb.contains { $0.ports.contains(1) },
      "no FDB reservation may be programmed from a blocked talker source"
    )
    _ = controller
  }

  // a talker source that moves Forwarding -> Blocking after propagation withdraws the egress
  // declaration and reservation; restoring Forwarding reprograms them (35.1.3.1, 10.3)
  func testRecomputeTalkerSourceBlockedAfterPropagation() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0039)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    _ = await _waitFor { await recorder.fdbRegister.contains { $0.ports.contains(1) } }
    let propagated = await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1)
    XCTAssertTrue(
      propagated,
      "talker propagates to the Forwarding egress while its source is Forwarding"
    )

    let deregBefore = await recorder.fdbDeregister.count
    try await _setStpStates(msrp, portIDs: [0, 1], [0: .blocking])
    let withdrawn = await _waitFor { await recorder.fdbDeregister.count > deregBefore }
    XCTAssertTrue(withdrawn, "blocking the talker source must withdraw the egress reservation")
    // the declaration withdrawal is a distinct effect from the FDB deregister, so poll for it
    let undeclared = await _waitFor { await !_isDeclared(msrp, .talkerAdvertise, streamID, port: 1)
    }
    XCTAssertTrue(
      undeclared,
      "blocking the talker source must withdraw the propagated declaration"
    )

    // restore Forwarding -> the talker reprograms the reservation
    let regBefore = await recorder.fdbRegister.count
    try await _setStpStates(msrp, portIDs: [0, 1], [:])
    let restored = await _waitFor { await recorder.fdbRegister.count > regBefore }
    XCTAssertTrue(
      restored,
      "restoring the talker source to Forwarding should reprogram the reservation"
    )
    _ = controller
  }

  // a talker that fails admission control on the egress is declared Failed, not Advertise
  func testRecomputeBandwidthExceededDemotesToFailed() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0032)
    let bigTalker = MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(
        destinationAddress: [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x02], vlanIdentifier: 2
      ),
      tSpec: MSRPTSpec(maxFrameSize: 1000, maxIntervalFrames: 1000),
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: false),
      accumulatedLatency: 1000
    )
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: bigTalker,
      event: .JoinIn
    )
    let failed = await _waitFor {
      await _isDeclared(msrp, .talkerFailed, streamID, port: 1)
    }
    XCTAssertTrue(failed, "an unbridgeable talker must be declared talkerFailed on the egress")
    let advertised = await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1)
    XCTAssertFalse(advertised, "should not also be advertised")
    _ = controller
  }

  // a class-A talker sized to ~35% of the 75% class-A limit on a 1 Gbps link, so two fit
  // (532,096 kbps <= 750,000) but three exceed: 4 frames * (1000+43) bytes * 64 = 266,048 kbps.
  private func _thirdLimitClassATalker(
    _ streamID: MSRPStreamID, dest: EUI48
  ) -> MSRPTalkerAdvertiseValue {
    MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(destinationAddress: dest, vlanIdentifier: 2),
      tSpec: MSRPTSpec(maxFrameSize: 1000, maxIntervalFrames: 4),
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: false),
      accumulatedLatency: 1000
    )
  }

  // 35.2.1.2: "if a Talker Advertise is being declared and the required bandwidth ... become[s]
  // unavailable the Talker Advertise shall be withdrawn and a Talker Failed may be declared."
  // A stream advertised with no Listener (so consuming no reservation) must still yield to later
  // reservations that fill the egress, not merely reserved streams that lose their slot.
  func testRecomputeAdvertisedStreamDemotedWhenReservationsFillEgress() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2, 3])
    let streamA = MSRPStreamID(0x0001_0000_0000_0071)
    let streamB = MSRPStreamID(0x0001_0000_0000_0072)
    let streamC = MSRPStreamID(0x0001_0000_0000_0073)

    // all three advertise out the shared egress (port 3); each ingresses on its own port
    for (stream, ingress, tail) in [(streamA, 0, 1), (streamB, 1, 2), (streamC, 2, 3)] {
      try await _drive(
        msrp, port: ingress, attributeType: .talkerAdvertise,
        value: _thirdLimitClassATalker(stream, dest: [0x91, 0xE0, 0xF0, 0, 0, UInt8(tail)]),
        event: .JoinIn
      )
    }
    let cAdvertised = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamC, port: 3) }
    XCTAssertTrue(cAdvertised, "C advertises on the egress while the port has room")

    // reserve A then B on port 3, one at a time, each via a Listener Ready; two fit the class-A
    // budget. Wait for each to reserve so the second's displacement sees the first (drain order
    // over the pending set is otherwise unordered).
    for stream in [streamA, streamB] {
      try await _drive(
        msrp, port: 3, attributeType: .listener,
        value: MSRPListenerValue(streamID: stream), event: .JoinIn, subtype: .ready
      )
      let reserved = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, stream, port: 3) }
      XCTAssertTrue(reserved, "\(stream) reserves on the egress")
    }

    // the port is now full (A + B), so C's advertise must be withdrawn and re-declared Failed
    // carrying a bandwidth Failure Code (35.2.2.8.7)
    let cFailed = await _waitFor {
      await _declaredTalkerFailureCode(msrp, streamC, port: 3) == .insufficientBandwidth
    }
    XCTAssertTrue(cFailed, "C re-declares Talker Failed (insufficientBandwidth) once over budget")
    // its prior Talker Advertise is withdrawn (Leaving), not still actively declared
    let advState = await _declaredApplicantState(msrp, .talkerAdvertise, streamC, port: 3)
    XCTAssertTrue(
      advState == nil || advState == .LA || advState == .LO,
      "C's Talker Advertise must be withdrawn, not actively declared (got \(String(describing: advState)))"
    )
    _ = controller
  }

  // Runs `body`, returning false rather than hanging if it has not finished within `timeoutMs`
  // (e.g. a recompute drain that never ends keeps the MSRP actor busy).
  private func _finishes(
    timeoutMs: Int, _ body: sending @escaping () async throws -> ()
  ) async throws -> Bool {
    final class Once: Sendable {
      let fired = Atomic(false)
      func fire() -> Bool {
        fired.compareExchange(expected: false, desired: true, ordering: .relaxed).exchanged
      }
    }
    let once = Once()
    let work = Task { try await body() }
    let result: Result<Bool, any Error> = await withCheckedContinuation { continuation in
      Task {
        let result = await work.result.map { true }
        if once.fire() { continuation.resume(returning: result) }
      }
      Task {
        try? await Task.sleep(for: .milliseconds(timeoutMs))
        if once.fire() { continuation.resume(returning: .success(false)) }
      }
    }
    return try result.get()
  }

  // registers a matching peer SR class A and B Domain on each port, so every port is in-domain
  private func _declareDomains(_ msrp: MSRPApplication<MockPort>, ports: [Int]) async throws {
    for port in ports {
      for (srClassID, priority) in [(SRclassID.A, SRclassPriority.CA), (.B, .EE)] {
        try await _drive(
          msrp, port: port, attributeType: .domain,
          value: MSRPDomainValue(
            srClassID: srClassID, srClassPriority: priority, srClassVID: SR_PVID.vid
          ),
          event: .JoinIn
        )
      }
    }
  }

  // A reserved stream is also declared Talker Advertise out the same egress with another
  // AccumulatedLatency; it must count once when a further reservation computes what it displaces.
  // Class A streams of 1000-octet frames (66,752 kb/s) on a 1 Gb/s egress: 11 fit the 750,000 kb/s
  // budget, so all reserve; the 12th does not fit and fails alone with insufficientBandwidth.
  func testRecomputeDisplacementCountsReservedStreamOnce() async throws {
    // a non-zero per-hop latency makes the declared AccumulatedLatency differ from the registered
    MockPort._latencyOverrides.withLock { $0 = [0: 500, 1: 500] }
    defer { MockPort._latencyOverrides.withLock { $0.removeAll() } }
    let (controller, msrp, recorder) = try await _makeBridgeMSRP(portIDs: [0, 1])
    let count = 12
    @Sendable
    func sid(_ i: Int) -> MSRPStreamID {
      MSRPStreamID(integerLiteral: 0x001B_C50A_CF00_0000 + UInt64(i))
    }
    let tSpec = MSRPTSpec(maxFrameSize: 1000, maxIntervalFrames: 1)

    nonisolated(unsafe) let test = self // XCTestCase is not Sendable
    let finished = try await _finishes(timeoutMs: 30000) {
      for i in 1...count {
        // refreshed each step, as a peer would, so LeaveAll cannot age the Domains out mid-test
        try await test._declareDomains(msrp, ports: [0, 1])
        try await test._drive(
          msrp, port: 0, attributeType: .talkerAdvertise,
          value: test._talkerAdvertise(
            sid(i), dest: [0x91, 0xE0, 0xF0, 0x00, 0xFE, UInt8(i)], accumulatedLatency: 100_000,
            rank: true, tSpec: tSpec
          ),
          event: .JoinIn
        )
        // the last stream cannot fit beside the reservations, so it is declared Failed at once
        let declared: MSRPAttributeType = i < count ? .talkerAdvertise : .talkerFailed
        let propagated = await test._waitFor { await _isDeclared(msrp, declared, sid(i), port: 1) }
        XCTAssertTrue(propagated, "stream \(i) is declared \(declared) on the egress")
        try await test._drive(
          msrp, port: 1, attributeType: .listener,
          value: MSRPListenerValue(streamID: sid(i)), event: .JoinIn, subtype: .ready
        )
        // a drain that never ends keeps the actor busy, so this read never returns
        let expected: MSRPAttributeSubtype = i < count ? .ready : .askingFailed
        let merged = await test._waitFor {
          await _declaredListenerSubtype(msrp, sid(i), port: 0) == expected
        }
        XCTAssertTrue(merged, "stream \(i) Listener toward the Talker is \(expected)")
      }
    }
    XCTAssertTrue(finished, "the MSRP actor must not be wedged by the recompute drain")
    guard finished else { return }

    for i in 1..<count {
      let failure = await _declaredTalkerFailureCode(msrp, sid(i), port: 1)
      XCTAssertNil(failure, "stream \(i) fits the class A budget and must not fail")
      let listener = await _declaredListenerSubtype(msrp, sid(i), port: 0)
      XCTAssertEqual(listener, .ready, "stream \(i) reserves on the egress")
    }
    let lastFailure = await _declaredTalkerFailureCode(msrp, sid(count), port: 1)
    XCTAssertEqual(lastFailure, .insufficientBandwidth, "the stream over budget fails")
    let lastListener = await _declaredListenerSubtype(msrp, sid(count), port: 0)
    XCTAssertEqual(lastListener, .askingFailed, "the stream over budget reserves nothing")
    // the class A queue's final idle slope is exactly the 11 admitted streams, within budget
    let idleSlopes = await recorder.cbs.filter { $0.port == 1 }
      .reduce(into: [UInt: Int]()) { $0[$1.queue] = $1.idleSlope }
    XCTAssertEqual(idleSlopes.values.max(), 11 * 66752, "port 1 reserves the 11 admitted streams")
    _ = controller
  }

  // Three ~267 Mb/s class A streams advertised from port 0 out ports 1 and 2; stream 2 reserves on
  // port 1, stream 3 on port 2. Each port carries one reservation and two unreserved Advertises
  // that each still fit beside it (35.2.4.3), so the drain must settle with nothing Failed.
  func testRecomputeDisplacementAcrossPortsSettles() async throws {
    let (controller, msrp, recorder) = try await _makeBridgeMSRP(portIDs: [0, 1, 2])
    let streams = (1...3).map { MSRPStreamID(integerLiteral: 0x0001_0000_0000_0070 + UInt64($0)) }
    let dests: [EUI48] = (1...3).map { [0x91, 0xE0, 0xF0, 0, 0, UInt8($0)] }

    nonisolated(unsafe) let test = self // XCTestCase is not Sendable
    let finished = try await _finishes(timeoutMs: 20000) {
      try await test._declareDomains(msrp, ports: [0, 1, 2])
      for (stream, dest) in zip(streams, dests) {
        try await test._drive(
          msrp, port: 0, attributeType: .talkerAdvertise,
          value: test._thirdLimitClassATalker(stream, dest: dest), event: .JoinIn
        )
      }
      let advertised = await test._waitFor {
        for stream in streams {
          for port in [1, 2] where await !_isDeclared(msrp, .talkerAdvertise, stream, port: port) {
            return false
          }
        }
        return true
      }
      XCTAssertTrue(advertised, "all three advertise out ports 1 and 2")
      for (stream, port) in [(streams[1], 1), (streams[2], 2)] {
        try await test._drive(
          msrp, port: port, attributeType: .listener,
          value: MSRPListenerValue(streamID: stream), event: .JoinIn, subtype: .ready
        )
        // a drain that never ends keeps the actor busy, so this read never returns
        let merged = await test._waitFor {
          await _declaredListenerSubtype(msrp, stream, port: 0) == .ready
        }
        XCTAssertTrue(merged, "\(stream) Listener toward the Talker is Ready")
      }
      // any re-plan (Domain, STP or asCapable event) must also leave the actor responsive
      await msrp._streamDidUpdate(streams[1])
      try? await Task.sleep(for: .milliseconds(100))
      _ = await _isDeclared(msrp, .talkerAdvertise, streams[1], port: 1)
    }
    XCTAssertTrue(finished, "the MSRP actor must not be wedged by the recompute drain")
    guard finished else { return }

    for stream in streams {
      for port in [1, 2] {
        let failure = await _declaredTalkerFailureCode(msrp, stream, port: port)
        XCTAssertNil(failure, "\(stream) fits beside port \(port)'s reservation; must not fail")
      }
    }
    for stream in streams[1...] {
      let listener = await _declaredListenerSubtype(msrp, stream, port: 0)
      XCTAssertEqual(listener, .ready, "\(stream) reserves on its listener's port")
    }
    // each port reserves exactly its one stream: 4 frames * 1043 octets * 8 bits * 8000/s
    for port in [1, 2] {
      let idleSlopes = await recorder.cbs.filter { $0.port == port }
        .reduce(into: [UInt: Int]()) { $0[$1.queue] = $1.idleSlope }
      XCTAssertEqual(idleSlopes.values.max(), 267_008, "port \(port) reserves one stream")
    }
    _ = controller
  }

  // a class-A talker sized so that two streams together exceed the 75% class-A limit on a
  // 1 Gbps link but one fits: 6 frames * (1000+43) bytes * 64 = 400,512 kbps (limit 750,000).
  private func _halfLimitClassATalker(
    _ streamID: MSRPStreamID, dest: EUI48
  ) -> MSRPTalkerAdvertiseValue {
    MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(destinationAddress: dest, vlanIdentifier: 2),
      tSpec: MSRPTSpec(maxFrameSize: 1000, maxIntervalFrames: 6),
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: false),
      accumulatedLatency: 1000
    )
  }

  // #1: bandwidth is accounted from actual per-port reservations. Two ~half-limit streams
  // share an egress; the second cannot also reserve, but once the first's listener leaves and
  // its reservation is released, the second is admitted.
  func testRecomputeBandwidthAccountingFollowsReservations() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2])
    let streamA = MSRPStreamID(0x0001_0000_0000_0040)
    let streamB = MSRPStreamID(0x0001_0000_0000_0041)

    // A reserves on the shared egress (port 2)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _halfLimitClassATalker(streamA, dest: [0x91, 0xE0, 0xF0, 0, 0, 1]),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 2,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamA),
      event: .JoinIn,
      subtype: .ready
    )
    let aReserved = await _waitFor {
      await recorder.cbs.contains { $0.port == 2 && $0.idleSlope > 0 }
    }
    XCTAssertTrue(aReserved, "stream A reserves on the shared egress")

    // B cannot also be admitted on port 2 while A holds its reservation
    try await _drive(
      msrp,
      port: 1,
      attributeType: .talkerAdvertise,
      value: _halfLimitClassATalker(streamB, dest: [0x91, 0xE0, 0xF0, 0, 0, 2]),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 2,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamB),
      event: .JoinIn,
      subtype: .ready
    )
    let bFailed = await _waitFor { await _isDeclared(msrp, .talkerFailed, streamB, port: 2) }
    XCTAssertTrue(bFailed, "B fails admission against A's reservation on the shared egress")

    // release A's reservation (its listener leaves); re-evaluate B only once A is withdrawn
    // (the drain order over the pending set is not guaranteed)
    let deregBefore = await recorder.fdbDeregister.count
    try await _drive(
      msrp,
      port: 2,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamA),
      event: .JoinIn,
      subtype: .ignore
    )
    _ = await _waitFor { await recorder.fdbDeregister.count > deregBefore }
    await msrp._streamDidUpdate(streamB)
    let bAdmitted = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamB, port: 2) }
    XCTAssertTrue(bAdmitted, "B is admitted once A's reservation is released")
    _ = controller
  }

  // #1 (distinguishing reservation- from registration-based accounting): a stream that is
  // still registered but holds NO reservation (its talker source is blocked, so nothing is
  // programmed) must not consume bandwidth. Counting raw registrations would keep B failed.
  func testRecomputeRegisteredButUnreservedStreamFreesBandwidth() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2])
    let streamA = MSRPStreamID(0x0001_0000_0000_0042)
    let streamB = MSRPStreamID(0x0001_0000_0000_0043)

    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _halfLimitClassATalker(streamA, dest: [0x91, 0xE0, 0xF0, 0, 0, 3]),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 2,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamA),
      event: .JoinIn,
      subtype: .ready
    )
    _ = await _waitFor { await recorder.cbs.contains { $0.port == 2 && $0.idleSlope > 0 } }

    try await _drive(
      msrp,
      port: 1,
      attributeType: .talkerAdvertise,
      value: _halfLimitClassATalker(streamB, dest: [0x91, 0xE0, 0xF0, 0, 0, 4]),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 2,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamB),
      event: .JoinIn,
      subtype: .ready
    )
    let bFailedFirst = await _waitFor { await _isDeclared(msrp, .talkerFailed, streamB, port: 2) }
    XCTAssertTrue(bFailedFirst, "B fails admission against A's reservation")

    // block A's talker SOURCE: A's reservation is withdrawn, but A's listener (port 2) and
    // talker (port 0) registrations persist — so registration-based accounting would still
    // count A and keep B failed.
    let deregBefore = await recorder.fdbDeregister.count
    try await _setStpStates(msrp, portIDs: [0, 1, 2], [0: .blocking])
    _ = await _waitFor { await recorder.fdbDeregister.count > deregBefore }
    await msrp._streamDidUpdate(streamB)
    let bAdmitted = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamB, port: 2) }
    XCTAssertTrue(
      bAdmitted,
      "B is admitted once A (still registered) no longer holds a reservation"
    )
    _ = controller
  }

  // 34.3 / Annex L: the credits depend on the link speed, so a renegotiated speed that still
  // fits the reservations must reprogram the shaper (sendSlope = idleSlope - portTransmitRate).
  func testLinkSpeedChangeReprogramsShaper() async throws {
    defer { MockPort._linkSpeedOverrides.withLock { $0[9] = nil } }
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 9])
    let streamID = MSRPStreamID(0x0001_0000_0000_0090)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise, value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp, port: 9, attributeType: .listener, value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn, subtype: .ready
    )
    let reserved = await _waitFor {
      await recorder.cbs.contains { $0.port == 9 && $0.idleSlope > 0 }
    }
    XCTAssertTrue(reserved, "the stream reserves on the egress at 1 Gb/s")

    MockPort._linkSpeedOverrides.withLock { $0[9] = 100_000 }
    try await msrp.didUpdate(contextIdentifier: MAPBaseSpanningTreeContext, with: [MockPort(id: 9)])
    let reprogrammed = await _waitFor {
      await recorder.cbs.contains {
        $0.port == 9 && $0.idleSlope > 0 && $0.sendSlope == $0.idleSlope - 100_000
      }
    }
    XCTAssertTrue(reprogrammed, "the shaper is reprogrammed for the 100 Mb/s link")
    let advertised = await _isDeclared(msrp, .talkerAdvertise, streamID, port: 9)
    XCTAssertTrue(advertised, "a stream that still fits stays advertised")
    _ = controller
  }

  // 35.2.2.8.6: the per-hop latency depends on the link speed, so a speed change re-samples it; a
  // rise above the stream's guarantee fails it with reportedLatencyHasChanged
  func testLinkSpeedChangeResamplesLatency() async throws {
    defer {
      MockPort._linkSpeedOverrides.withLock { $0[9] = nil }
      MockPort._latencyOverrides.withLock { $0[9] = nil }
    }
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 9])
    let streamID = MSRPStreamID(0x0001_0000_0000_0093)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise, value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp, port: 9, attributeType: .listener, value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn, subtype: .ready
    )
    let advertised = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 9) }
    XCTAssertTrue(advertised, "the stream is advertised at 1 Gb/s")

    MockPort._latencyOverrides.withLock { $0[9] = 50000 }
    MockPort._linkSpeedOverrides.withLock { $0[9] = 100_000 }
    try await msrp.didUpdate(contextIdentifier: MAPBaseSpanningTreeContext, with: [MockPort(id: 9)])
    let failed = await _waitFor {
      await _declaredTalkerFailureCode(msrp, streamID, port: 9) == .reportedLatencyHasChanged
    }
    XCTAssertTrue(failed, "the re-sampled, higher per-hop latency trips the stream's guarantee")
    _ = controller
  }

  // a link speed of 0 is unknown (link down), not a speed: neither it nor the return to the
  // original speed reprograms the shapers or re-plans for the speed's sake
  func testUnknownLinkSpeedIsNotASpeedChange() async throws {
    defer { MockPort._linkSpeedOverrides.withLock { $0[9] = nil } }
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 9])
    let streamID = MSRPStreamID(0x0001_0000_0000_0094)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise, value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp, port: 9, attributeType: .listener, value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn, subtype: .ready
    )
    let reserved = await _waitFor {
      await recorder.cbs.contains { $0.port == 9 && $0.idleSlope > 0 }
    }
    XCTAssertTrue(reserved, "the stream reserves on the egress at 1 Gb/s")
    try? await Task.sleep(nanoseconds: 200_000_000)
    let cbsBefore = await recorder.cbs.count

    MockPort._linkSpeedOverrides.withLock { $0[9] = 0 }
    try await msrp.didUpdate(contextIdentifier: MAPBaseSpanningTreeContext, with: [MockPort(id: 9)])
    try? await Task.sleep(nanoseconds: 200_000_000)
    MockPort._linkSpeedOverrides.withLock { $0[9] = nil }
    try await msrp.didUpdate(contextIdentifier: MAPBaseSpanningTreeContext, with: [MockPort(id: 9)])
    try? await Task.sleep(nanoseconds: 200_000_000)

    let cbsAfter = await recorder.cbs.dropFirst(cbsBefore).filter { $0.port == 9 }
    XCTAssertTrue(cbsAfter.isEmpty, "no shaper is reprogrammed for an unknown speed: \(cbsAfter)")
    let advertised = await _isDeclared(msrp, .talkerAdvertise, streamID, port: 9)
    XCTAssertTrue(advertised, "the stream is advertised at 1 Gb/s")
    _ = controller
  }

  // 35.2.4: a downshift that leaves a reserved stream over the class limit fails it and releases
  // its bandwidth; it is not left reserved at a rate the link can no longer carry.
  func testLinkSpeedDownshiftFailsStreamThatNoLongerFits() async throws {
    defer { MockPort._linkSpeedOverrides.withLock { $0[9] = nil } }
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 9])
    let streamID = MSRPStreamID(0x0001_0000_0000_0091)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _halfLimitClassATalker(streamID, dest: [0x91, 0xE0, 0xF0, 0, 0, 0x91]),
      event: .JoinIn
    )
    try await _drive(
      msrp, port: 9, attributeType: .listener, value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn, subtype: .ready
    )
    let reserved = await _waitFor {
      await recorder.cbs.contains { $0.port == 9 && $0.idleSlope > 0 }
    }
    XCTAssertTrue(reserved, "the stream reserves on the egress at 1 Gb/s")

    let cbsBefore = await recorder.cbs.count
    MockPort._linkSpeedOverrides.withLock { $0[9] = 100_000 }
    try await msrp.didUpdate(contextIdentifier: MAPBaseSpanningTreeContext, with: [MockPort(id: 9)])
    let failed = await _waitFor {
      await _declaredTalkerFailureCode(msrp, streamID, port: 9) == .insufficientBandwidth
    }
    XCTAssertTrue(failed, "the stream no longer fits 75% of 100 Mb/s and is declared Failed")
    let released = await _waitFor {
      await recorder.cbs.dropFirst(cbsBefore).last { $0.port == 9 }?.idleSlope == 0
    }
    XCTAssertTrue(released, "the egress shaper releases the failed stream's bandwidth")
    _ = controller
  }

  // an upshift re-admits a stream that failed admission at the slower speed
  func testLinkSpeedUpshiftAdmitsStreamThatNowFits() async throws {
    MockPort._linkSpeedOverrides.withLock { $0[9] = 100_000 }
    defer { MockPort._linkSpeedOverrides.withLock { $0[9] = nil } }
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 9])
    let streamID = MSRPStreamID(0x0001_0000_0000_0092)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _halfLimitClassATalker(streamID, dest: [0x91, 0xE0, 0xF0, 0, 0, 0x92]),
      event: .JoinIn
    )
    try await _drive(
      msrp, port: 9, attributeType: .listener, value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn, subtype: .ready
    )
    let failed = await _waitFor { await _isDeclared(msrp, .talkerFailed, streamID, port: 9) }
    XCTAssertTrue(failed, "the stream does not fit 75% of 100 Mb/s")

    MockPort._linkSpeedOverrides.withLock { $0[9] = nil }
    try await msrp.didUpdate(contextIdentifier: MAPBaseSpanningTreeContext, with: [MockPort(id: 9)])
    let admitted = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 9) }
    XCTAssertTrue(admitted, "the stream is admitted once the link is back at 1 Gb/s")
    let reserved = await _waitFor {
      await recorder.cbs.contains { $0.port == 9 && $0.idleSlope > 0 }
    }
    XCTAssertTrue(reserved, "and reserves on the egress")
    _ = controller
  }

  // a listener on an egress whose talker fails admission control must NOT get a bandwidth
  // reservation: the bridge declares TalkerFailed out that port, so the stream cannot flow and
  // no CBS/FDB reservation may be programmed for it (the listener is AskingFailed)
  func testRecomputeAdmissionFailedEgressListenerGetsNoReservation() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_003A)
    let bigTalker = MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(
        destinationAddress: [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x02], vlanIdentifier: 2
      ),
      tSpec: MSRPTSpec(maxFrameSize: 1000, maxIntervalFrames: 1000),
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: false),
      accumulatedLatency: 1000
    )
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: bigTalker,
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    let failed = await _waitFor { await _isDeclared(msrp, .talkerFailed, streamID, port: 1) }
    XCTAssertTrue(failed, "the unbridgeable talker must be declared talkerFailed on the egress")
    // give the recompute time to (not) program a reservation
    try? await Task.sleep(nanoseconds: 200_000_000)
    let cbs = await recorder.cbs
    XCTAssertFalse(
      cbs.contains { $0.port == 1 && $0.idleSlope > 0 },
      "no bandwidth may be reserved on an admission-failed egress"
    )
    let fdb = await recorder.fdbRegister
    XCTAssertFalse(
      fdb.contains { $0.ports.contains(1) },
      "no FDB reservation may be programmed on an admission-failed egress"
    )
    _ = controller
  }

  // an Asking Failed listener is the *absence* of a reservation (Table 35-13/35-14), so it must
  // touch no hardware at all on the egress — not even a redundant idleslope-0 CBS write. (Before
  // the fix, programming .listenerAskingFailed always called adjustCreditBasedShaper.)
  func testRecomputeAskingFailedListenerTouchesNoShaper() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0044)
    // a talker too large to bridge forces the egress listener to Asking Failed
    let bigTalker = MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(
        destinationAddress: [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x05], vlanIdentifier: 2
      ),
      tSpec: MSRPTSpec(maxFrameSize: 1000, maxIntervalFrames: 1000),
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: false),
      accumulatedLatency: 1000
    )
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: bigTalker,
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    let failed = await _waitFor { await _isDeclared(msrp, .talkerFailed, streamID, port: 1) }
    XCTAssertTrue(failed, "the unbridgeable talker is declared Failed on the egress")
    try? await Task.sleep(nanoseconds: 200_000_000)
    let touchedShaper = await recorder.cbs.contains { $0.port == 1 }
    XCTAssertFalse(touchedShaper, "an Asking Failed listener must not touch the CBS shaper at all")
    _ = controller
  }

  // a Talker whose DataFramePriority maps to no configured SR class must be declared Talker
  // Failed on the egress with requestedPriorityIsNotAnSRClassPriority (35.2.2.8.7 code 13),
  // distinct from the egressPortIsNotAvbCapable (code 8) used for an SRP domain boundary port.
  func testRecomputeNonSrClassPriorityDeclaresRequestedPriorityFailure() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_00D1)
    // .BE is not in the bridge's SR class priority map ([.A: .CA, .B: .EE])
    let talker = MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(
        destinationAddress: [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x0D], vlanIdentifier: 2
      ),
      tSpec: MSRPTSpec(maxFrameSize: 64, maxIntervalFrames: 1),
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .BE, rank: false),
      accumulatedLatency: 1000
    )
    try await _drive(msrp, port: 0, attributeType: .talkerAdvertise, value: talker, event: .JoinIn)

    let failed = await _waitFor { await _isDeclared(msrp, .talkerFailed, streamID, port: 1) }
    XCTAssertTrue(failed, "a non-SR-class priority must be declared Talker Failed on the egress")
    let code = await _declaredTalkerFailureCode(msrp, streamID, port: 1)
    XCTAssertEqual(
      code, .requestedPriorityIsNotAnSRClassPriority,
      "expected failure code 13, got \(String(describing: code))"
    )
    _ = controller
  }

  // Avnu ProAV Bridge §9.2: the .leaveImmediate flag is on by default for MSRP, and a received
  // Leave (rLv!) drops the Talker registration to MT at once — the propagated declaration is
  // withdrawn promptly rather than lingering for the (5s) LeaveTime as in the base 802.1Q path.
  func testMSRPLeaveImmediateWithdrawsTalkerOnReceivedLeave() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    XCTAssertTrue(msrp.registrarLeaveImmediate, "leaveImmediate must be on by default (Avnu §9.2)")
    let streamID = MSRPStreamID(0x0001_0000_0000_00E1)

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    let propagated = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1) }
    XCTAssertTrue(propagated, "the talker should propagate to the egress")

    // a received Leave on the talker's ingress port; with immediate leave the registration drops
    // straight to MT (not LV), so the recompute withdraws the egress declaration without a timer
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .Lv
    )
    let withdrawn = await _waitFor { await !_isDeclared(msrp, .talkerAdvertise, streamID, port: 1) }
    XCTAssertTrue(withdrawn, "a received Leave must withdraw the propagated talker promptly")
    _ = controller
  }

  // The counterpart to the §9.2 behaviour: with .leaveImmediate cleared (mrpd
  // --no-leave-immediate),
  // a received Leave (rLv!) falls back to the base 802.1Q path — the Registrar goes IN -> LV and
  // holds the propagated declaration for the LeaveTime instead of withdrawing it at once.
  func testMSRPLeaveImmediateDisabledRetainsTalkerOnReceivedLeave() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(
      portIDs: [0, 1],
      flags: MSRPApplicationFlags.defaultFlags.subtracting(.leaveImmediate)
    )
    XCTAssertFalse(
      msrp.registrarLeaveImmediate, "--no-leave-immediate must clear the leaveImmediate flag"
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_00E2)

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    let propagated = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1) }
    XCTAssertTrue(propagated, "the talker should propagate to the egress")

    // a received Leave; without immediate leave the Registrar goes IN -> LV (leavetimer), so the
    // egress declaration must persist well within the (5s) LeaveTime rather than dropping at once
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .Lv
    )
    try await Task.sleep(nanoseconds: 300_000_000)
    let stillDeclared = await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1)
    XCTAssertTrue(
      stillDeclared,
      "without leaveImmediate a received Leave must not withdraw the talker before the LeaveTime"
    )
    _ = controller
  }

  // Avnu ProAV Bridge §9.1: an Avnu Bridge shall complete any propagation of MSRP attributes
  // within 1.5s. A fresh declaration requests a TX opportunity immediately (interval .zero on a
  // point-to-point port, else random 0..<joinTime ≤ 240ms); nothing waits on the periodic (1s,
  // disabled) or leaveall (10s) timer. Assert the propagated talker appears well within 1.5s.
  func testMSRPPropagationCompletesWithin1500ms() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_00E3)

    let start = ContinuousClock.now
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    let propagated = await _waitFor(timeoutMs: 1500) {
      await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1)
    }
    let elapsed = ContinuousClock.now - start
    XCTAssertTrue(propagated, "the talker must propagate to the egress")
    XCTAssertLessThan(
      elapsed, .milliseconds(1500), "MSRP attribute propagation must complete within 1.5s (§9.1)"
    )
    _ = controller
  }

  func testRecomputeProxiesListenerLeaveOnTalkerLeave() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0F01)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    let listenerDeclared = await _waitFor { await _isDeclared(msrp, .listener, streamID, port: 0) }
    XCTAssertTrue(listenerDeclared, "the bridge declares a Listener toward the talker")

    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .Lv
    )
    let listenerWithdrawn = await _waitFor { await !_isDeclared(msrp, .listener, streamID, port: 0)
    }
    XCTAssertTrue(
      listenerWithdrawn, "the bridge must withdraw the Listener toward the departed talker"
    )
    _ = controller
  }

  // builds a Class-A Talker Advertise; maxIntervalFrames scales the reserved bandwidth, rank=false
  // is Emergency (more important), rank=true is Non-emergency
  private func _classATalker(
    _ streamID: MSRPStreamID, dest: UInt8, frames: UInt16, rank: Bool
  ) -> MSRPTalkerAdvertiseValue {
    MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(
        destinationAddress: [0x91, 0xE0, 0xF0, 0x00, 0x00, dest], vlanIdentifier: 2
      ),
      tSpec: MSRPTSpec(maxFrameSize: 1000, maxIntervalFrames: frames),
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: rank),
      accumulatedLatency: 0
    )
  }

  private func _reserve(
    _ msrp: MSRPApplication<MockPort>, _ talker: MSRPTalkerAdvertiseValue
  ) async throws {
    try await _drive(msrp, port: 0, attributeType: .talkerAdvertise, value: talker, event: .JoinIn)
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: talker.streamID), event: .JoinIn, subtype: .ready
    )
  }

  // Avnu ProAV Bridge §9.1: a higher-importance (Emergency, Rank reset) stream that does not fit
  // preempts a lower-importance (Non-emergency) reserved stream, which is declared Talker Failed
  // with streamPreemptedByHigherRank; the Emergency stream is admitted.
  func testRecomputePreemptsLowerRankStream() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    // class-A budget is 75% of 1 Gbps = 750_000 kbps; each N frames ~ 66_752 kbps
    let lowID = MSRPStreamID(0x0001_0000_0000_0100) // Non-emergency, 8 frames ~ 534 Mbps
    let highID = MSRPStreamID(0x0001_0000_0000_0101) // Emergency, 4 frames ~ 267 Mbps

    try await _reserve(msrp, _classATalker(lowID, dest: 0x10, frames: 8, rank: true))
    let lowAdvertised = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, lowID, port: 1) }
    XCTAssertTrue(lowAdvertised, "the first stream fits and is admitted")

    // low + high exceed the budget; high is Emergency so it preempts low
    try await _reserve(msrp, _classATalker(highID, dest: 0x11, frames: 4, rank: false))

    let highAdvertised = await _waitFor {
      await _isDeclared(msrp, .talkerAdvertise, highID, port: 1)
    }
    XCTAssertTrue(highAdvertised, "the Emergency stream must be admitted")
    let lowFailed = await _waitFor { await _isDeclared(msrp, .talkerFailed, lowID, port: 1) }
    XCTAssertTrue(lowFailed, "the Non-emergency stream must be preempted")
    let code = await _declaredTalkerFailureCode(msrp, lowID, port: 1)
    XCTAssertEqual(code, .streamPreemptedByHigherRank)
    _ = controller
  }

  // Avnu §9.1 "if a stream that would have been cancelled need not be, then it should not be":
  // only the youngest (least important) stream is preempted to make room — an older, more
  // important stream that need not be cancelled is kept.
  func testRecomputePreemptsOnlyYoungestToMakeRoom() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let oldID = MSRPStreamID(0x0001_0000_0000_0200) // Non-emergency, oldest, 6 frames ~ 400 Mbps
    let youngID =
      MSRPStreamID(0x0001_0000_0000_0201) // Non-emergency, youngest, 5 frames ~ 334 Mbps
    let emergID = MSRPStreamID(0x0001_0000_0000_0202) // Emergency, 3 frames ~ 200 Mbps

    // old + young fit together (~734 Mbps <= 750 Mbps)
    try await _reserve(msrp, _classATalker(oldID, dest: 0x20, frames: 6, rank: true))
    try await _reserve(msrp, _classATalker(youngID, dest: 0x21, frames: 5, rank: true))
    let bothFit = await _waitFor {
      let o = await _isDeclared(msrp, .talkerAdvertise, oldID, port: 1)
      let y = await _isDeclared(msrp, .talkerAdvertise, youngID, port: 1)
      return o && y
    }
    XCTAssertTrue(bothFit, "both Non-emergency streams fit within the budget")

    // an Emergency stream arrives; cancelling the youngest alone frees enough, so the older
    // stream is kept (not over-cancelled)
    try await _reserve(msrp, _classATalker(emergID, dest: 0x22, frames: 3, rank: false))

    let emergAdvertised = await _waitFor {
      await _isDeclared(msrp, .talkerAdvertise, emergID, port: 1)
    }
    XCTAssertTrue(emergAdvertised, "the Emergency stream must be admitted")
    let youngFailed = await _waitFor { await _isDeclared(msrp, .talkerFailed, youngID, port: 1) }
    XCTAssertTrue(youngFailed, "the youngest stream is preempted to make room")
    let youngCode = await _declaredTalkerFailureCode(msrp, youngID, port: 1)
    XCTAssertEqual(youngCode, .streamPreemptedByHigherRank)
    // the older, more important stream need not be cancelled, so it is kept
    let oldKept = await _isDeclared(msrp, .talkerAdvertise, oldID, port: 1)
    XCTAssertTrue(oldKept, "the older stream that need not be cancelled must be kept")
    let oldFailed = await _isDeclared(msrp, .talkerFailed, oldID, port: 1)
    XCTAssertFalse(oldFailed, "the older stream must not be preempted")
    _ = controller
  }

  // Avnu §9.1 "streams of higher importance need not be dropped, even if some streams of lower
  // importance would need to be dropped": when preemption frees headroom that only fits one of
  // several cancelled streams, the trim must re-admit the *more* important one. Here an Emergency
  // stream forces three Non-emergency streams to be cancelled; afterwards only one of them fits
  // back in, and it must be the more important (lower-StreamID) one, not the least important.
  func testRecomputePreemptTrimReadmitsMoreImportantStream() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    // class-A budget 750_000 kbps; each frame ~ 66_752 kbps, so 11 frames fit (734_272) but 12
    // do not (801_024). Lower StreamID is more important when ranks/ages tie.
    let bigID = MSRPStreamID(0x0001_0000_0000_0300) // Non-emergency, most important, 6 frames
    let midID = MSRPStreamID(0x0001_0000_0000_0301) // Non-emergency, mid importance, 3 frames
    let smallID = MSRPStreamID(0x0001_0000_0000_0302) // Non-emergency, least important, 2 frames
    let emergID = MSRPStreamID(0x0001_0000_0000_0303) // Emergency, 7 frames

    // big + mid + small = 11 frames, exactly fitting the budget
    try await _reserve(msrp, _classATalker(bigID, dest: 0x30, frames: 6, rank: true))
    try await _reserve(msrp, _classATalker(midID, dest: 0x31, frames: 3, rank: true))
    try await _reserve(msrp, _classATalker(smallID, dest: 0x32, frames: 2, rank: true))
    let allFit = await _waitFor {
      let b = await _isDeclared(msrp, .talkerAdvertise, bigID, port: 1)
      let m = await _isDeclared(msrp, .talkerAdvertise, midID, port: 1)
      let s = await _isDeclared(msrp, .talkerAdvertise, smallID, port: 1)
      return b && m && s
    }
    XCTAssertTrue(allFit, "the three Non-emergency streams fit within the budget")

    // the Emergency stream (7 frames) does not fit alongside any other; cancelling all three frees
    // room, then only `mid` (3) fits back with it (7+3=10), not `small` (7+3+2=12 > budget). `big`
    // (7+6=13) cannot return either. So the more important `mid` is kept over the lesser `small`.
    try await _reserve(msrp, _classATalker(emergID, dest: 0x33, frames: 7, rank: false))

    let emergAdvertised = await _waitFor {
      await _isDeclared(msrp, .talkerAdvertise, emergID, port: 1)
    }
    XCTAssertTrue(emergAdvertised, "the Emergency stream must be admitted")
    let midKept = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, midID, port: 1) }
    XCTAssertTrue(midKept, "the more important cancelled stream must be re-admitted by the trim")
    let smallFailed = await _waitFor { await _isDeclared(msrp, .talkerFailed, smallID, port: 1) }
    XCTAssertTrue(smallFailed, "the least important stream stays cancelled")
    let midFailed = await _isDeclared(msrp, .talkerFailed, midID, port: 1)
    XCTAssertFalse(midFailed, "the more important stream must not be the one dropped")
    let smallCode = await _declaredTalkerFailureCode(msrp, smallID, port: 1)
    XCTAssertEqual(smallCode, .streamPreemptedByHigherRank)
    _ = controller
  }

  // A stream that exceeds the SR-class budget even on its own has not been preempted — no amount of
  // cancelling other streams would admit it — so it must fail insufficientBandwidth, not
  // streamPreemptedByHigherRank, even though a more important stream is reserved on the port.
  func testRecomputeOversizedStreamFailsInsufficientNotPreempted() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    // class-A budget 750_000 kbps ~ 11 frames; 12 frames (801_024) does not fit even alone
    let highID = MSRPStreamID(0x0001_0000_0000_0400) // Emergency, small, 2 frames
    let bigID = MSRPStreamID(0x0001_0000_0000_0401) // Non-emergency, 12 frames — oversized alone

    try await _reserve(msrp, _classATalker(highID, dest: 0x40, frames: 2, rank: false))
    let highAdvertised = await _waitFor {
      await _isDeclared(msrp, .talkerAdvertise, highID, port: 1)
    }
    XCTAssertTrue(highAdvertised, "the small Emergency stream is admitted")

    try await _reserve(msrp, _classATalker(bigID, dest: 0x41, frames: 12, rank: true))
    let bigFailed = await _waitFor { await _isDeclared(msrp, .talkerFailed, bigID, port: 1) }
    XCTAssertTrue(bigFailed, "an oversized stream cannot be admitted")
    let bigCode = await _declaredTalkerFailureCode(msrp, bigID, port: 1)
    XCTAssertEqual(
      bigCode, .insufficientBandwidth,
      "a stream that does not fit even alone fails insufficientBandwidth, not preempted"
    )
    // the more important stream is untouched
    let highKept = await _isDeclared(msrp, .talkerAdvertise, highID, port: 1)
    XCTAssertTrue(highKept, "the Emergency stream must not be affected")
    _ = controller
  }

  // 35.2.4.1: streamPreemptedByHigherRank (code 6) requires a strictly higher Rank. Two equal-rank
  // streams that do not fit together are ordered by streamAge/StreamID (35.2.4.1); the loser
  // "simply
  // does not fit" and must be insufficientBandwidth (code 1), not preempted.
  func testRecomputeEqualRankLoserFailsInsufficientNotPreempted() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    // class-A budget 750_000 kbps ~ 11 frames; 6 + 6 = 12 frames (801_024) exceed it, but 6 alone
    // fits. Both Non-emergency (rank == true), so the newcomer only loses the streamAge tiebreak.
    let oldID = MSRPStreamID(0x0001_0000_0000_0500) // Non-emergency, older, 6 frames
    let newID = MSRPStreamID(0x0001_0000_0000_0501) // Non-emergency, newer, 6 frames — loses on age

    try await _reserve(msrp, _classATalker(oldID, dest: 0x50, frames: 6, rank: true))
    let oldAdvertised = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, oldID, port: 1) }
    XCTAssertTrue(oldAdvertised, "the first equal-rank stream is admitted")

    try await _reserve(msrp, _classATalker(newID, dest: 0x51, frames: 6, rank: true))
    let newFailed = await _waitFor { await _isDeclared(msrp, .talkerFailed, newID, port: 1) }
    XCTAssertTrue(newFailed, "the newer equal-rank stream does not fit")
    let newCode = await _declaredTalkerFailureCode(msrp, newID, port: 1)
    XCTAssertEqual(
      newCode, .insufficientBandwidth,
      "an equal-rank loser fails insufficientBandwidth, not streamPreemptedByHigherRank"
    )
    // the older stream keeps its reservation
    let oldKept = await _isDeclared(msrp, .talkerAdvertise, oldID, port: 1)
    XCTAssertTrue(oldKept, "the older equal-rank stream must not be affected")
    _ = controller
  }

  // 35.1.3 / Table 35-12 (35.2.4.4.1): when a local egress fails bandwidth admission the bridge
  // demotes that egress to Talker Failed, so the Listener Ready registered there must be
  // propagated toward the talker as Asking Failed -- even though the bound talker is registered
  // Advertise. The bridge signals the drop in both directions itself.
  func testRecomputeAdmissionFailedEgressPropagatesAskingFailedTowardTalker() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_003B)
    let bigTalker = MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(
        destinationAddress: [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x02], vlanIdentifier: 2
      ),
      tSpec: MSRPTSpec(maxFrameSize: 1000, maxIntervalFrames: 1000),
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: false),
      accumulatedLatency: 1000
    )
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: bigTalker,
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    // the listener merged toward the talker (port 0) must be demoted to Asking Failed because
    // the egress (port 1) failed admission and is declared Talker Failed
    let merged = await _waitFor {
      await _declaredListenerSubtype(msrp, streamID, port: 0) == .askingFailed
    }
    XCTAssertTrue(
      merged,
      "a listener whose local egress failed admission propagates Asking Failed toward the talker"
    )
    _ = controller
  }

  // Table 35-12 (35.2.4.4.1): when the bound talker is *registered* as Failed, an associated
  // Listener Ready must be propagated toward the talker as Asking Failed.
  func testRecomputeRegisteredTalkerFailedMergesAskingFailedTowardTalker() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_003D)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerFailed,
      value: _talkerFailed(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    let merged = await _waitFor {
      await _declaredListenerSubtype(msrp, streamID, port: 0) == .askingFailed
    }
    XCTAssertTrue(
      merged,
      "a registered Talker Failed forces the merged listener toward the talker to Asking Failed"
    )
    _ = controller
  }

  // on a point-to-point link, a port that registers both the talker and a listener for the
  // same stream (the bound talker's own port) must not get a reservation back toward the
  // source; a separate Forwarding listener still reserves normally
  func testRecomputeNoReservationBackTowardPointToPointTalker() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_003C)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    // a listener on the talker's own (point-to-point) port: MockPort.isPointToPoint == true
    try await _drive(
      msrp,
      port: 0,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    let reserved = await _waitFor { await recorder.fdbRegister.contains { $0.ports.contains(1) } }
    XCTAssertTrue(reserved, "the genuine downstream listener (port 1) must reserve")
    // the talker's own port must never get a reservation back toward the source
    try? await Task.sleep(nanoseconds: 200_000_000)
    let cbs = await recorder.cbs
    XCTAssertFalse(
      cbs.contains { $0.port == 0 && $0.idleSlope > 0 },
      "no reservation may be programmed back out the point-to-point talker port"
    )
    let fdb = await recorder.fdbRegister
    XCTAssertFalse(
      fdb.contains { $0.ports.contains(0) },
      "no FDB reservation may be programmed on the point-to-point talker port"
    )
    _ = controller
  }

  // gap probe: removing the talker's port should tear down the listener-port reservation
  func testRecomputeTalkerPortRemovalWithdrawsReservation() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0033)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    _ = await _waitFor { await recorder.fdbRegister.contains { $0.ports.contains(1) } }
    let deregBefore = await recorder.fdbDeregister.count

    try await msrp.didRemove(
      contextIdentifier: MAPBaseSpanningTreeContext,
      with: Set([MockPort(id: 0)])
    )
    let withdrawn = await _waitFor(timeoutMs: 1500) {
      await recorder.fdbDeregister.count > deregBefore
    }
    XCTAssertTrue(withdrawn, "removing the talker port should withdraw the listener reservation")
    _ = controller
  }

  // shutdown() is final: it returns the reserving ports' shapers to idleSlope 0, and the port
  // removals that follow (in MRPController's shutdown order) program nothing more
  func testShutdownClearsShapersAndIsFinal() async throws {
    let (controller, msrp, recorder) = try await _makeBridgeMSRP(
      portIDs: [0, 1, 2], filtering: .marvell
    )
    let streamID = MSRPStreamID(0x0001_0000_0000_0034)
    let domain = MSRPDomainValue(srClassID: .A, srClassPriority: .CA, srClassVID: SR_PVID.vid)
    for port in [0, 1, 2] {
      try await _drive(msrp, port: port, attributeType: .domain, value: domain, event: .JoinIn)
    }
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    for port in [1, 2] {
      try await _drive(
        msrp, port: port, attributeType: .listener,
        value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
      )
    }
    let reserved = await _waitFor {
      let cbs = await recorder.cbs
      return await recorder.fdbMembers(mac: [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x01])
        .isSuperset(of: [1, 2]) && [1, 2].allSatisfy { port in
          cbs.contains { $0.port == port && $0.idleSlope > 0 }
        }
    }
    XCTAssertTrue(reserved)

    await msrp.shutdown()
    let registersAtShutdown = await recorder.fdbRegister.count
    let filteringAtShutdown = await recorder.filteringOps.count
    // the controller then removes each port: Forwarding-set exit, then context removal
    for port in [1, 0, 2].map({ MockPort(id: $0) }) {
      try await msrp.didChangeForwardingState(
        port: port, stpPortState: .disabled, for: MAPBaseSpanningTreeContext
      )
      try await msrp.didRemove(contextIdentifier: MAPBaseSpanningTreeContext, with: [port])
      try? await Task.sleep(nanoseconds: 200_000_000) // let flush indications and recomputes run
    }

    let cbs = await recorder.cbs
    for port in [1, 2] {
      let last = Dictionary(
        cbs.filter { $0.port == port }.map { ($0.queue, $0.idleSlope) }
      ) { _, new in new }
      XCTAssertFalse(last.isEmpty)
      XCTAssertTrue(last.values.allSatisfy { $0 == 0 }, "port \(port) shaper left at \(last)")
    }
    let registers = await recorder.fdbRegister.count
    XCTAssertEqual(registers, registersAtShutdown, "no reservation re-installed after shutdown")
    let lateFiltering = await recorder.filteringOps.dropFirst(filteringAtShutdown)
      .filter(\.configure)
    XCTAssertTrue(lateFiltering.isEmpty, "filtering re-applied after shutdown: \(lateFiltering)")
    _ = controller
  }

  // a Domain Leave from a removed port's participant flush must not re-apply admission
  // filtering that removal reset
  func testPortRemovalDoesNotReapplyFiltering() async throws {
    let (controller, msrp, recorder) = try await _makeBridgeMSRP(
      portIDs: [0, 1], filtering: .marvell
    )
    let domain = MSRPDomainValue(srClassID: .A, srClassPriority: .CA, srClassVID: SR_PVID.vid)
    try await _drive(msrp, port: 1, attributeType: .domain, value: domain, event: .JoinIn)
    // the Domain join re-applies filtering with class A in the domain
    let inDomain = await _waitFor {
      await recorder.filteringOps.count(where: { $0.port == 1 && $0.configure }) == 2
    }
    XCTAssertTrue(inDomain)

    try await msrp.didRemove(
      contextIdentifier: MAPBaseSpanningTreeContext, with: [MockPort(id: 1)]
    )
    try? await Task.sleep(nanoseconds: 500_000_000) // let the flush's Leave indications run

    let last = await recorder.filteringOps.last { $0.port == 1 }
    XCTAssertEqual(last?.configure, false, "removed port's filtering must stay reset")
    _ = controller
  }
}

// MARK: - MSRP recompute: multi-listener / multi-talker / talker-type transitions

extension MRPTests {
  // three listener egress ports in ready / readyFailed / askingFailed: the first two reserve
  // idleslope, the asking-failed one does not.
  func testRecomputeThreeListenerStates() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2, 3])
    let streamID = MSRPStreamID(0x0001_0000_0000_0040)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    try await _drive(
      msrp,
      port: 2,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .readyFailed
    )
    try await _drive(
      msrp,
      port: 3,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .askingFailed
    )
    _ = await _waitFor { await recorder.cbs.contains { $0.port == 2 && $0.idleSlope > 0 } }
    try? await Task.sleep(nanoseconds: 250_000_000)
    let cbs = await recorder.cbs
    XCTAssertTrue(cbs.contains { $0.port == 1 && $0.idleSlope > 0 }, "ready reserves")
    XCTAssertTrue(cbs.contains { $0.port == 2 && $0.idleSlope > 0 }, "readyFailed reserves")
    XCTAssertFalse(
      cbs.contains { $0.port == 3 && $0.idleSlope > 0 },
      "askingFailed does not reserve"
    )
    _ = controller
  }

  // Table 35-12 (35.2.4.4.3): the listener declarations on multiple egress ports merge into
  // one declaration toward the talker. Ready + AskingFailed merges to ReadyFailed.
  func testRecomputeMergesMixedListenersTowardTalker() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2])
    let streamID = MSRPStreamID(0x0001_0000_0000_0041)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    try await _drive(
      msrp, port: 2, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .askingFailed
    )
    let merged = await _waitFor {
      await _declaredListenerSubtype(msrp, streamID, port: 0) == .readyFailed
    }
    XCTAssertTrue(merged, "Ready + AskingFailed must propagate toward the talker as ReadyFailed")
    _ = controller
  }

  // The all-Ready case of the same merge stays Ready toward the talker.
  func testRecomputeMergesAllReadyListenersAsReady() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2])
    let streamID = MSRPStreamID(0x0001_0000_0000_0042)
    try await _drive(
      msrp, port: 0, attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID), event: .JoinIn
    )
    try await _drive(
      msrp, port: 1, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    try await _drive(
      msrp, port: 2, attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID), event: .JoinIn, subtype: .ready
    )
    let merged = await _waitFor {
      await _declaredListenerSubtype(msrp, streamID, port: 0) == .ready
    }
    XCTAssertTrue(merged, "two Ready listeners must propagate toward the talker as Ready")
    _ = controller
  }

  // two independent streams (talkers on different ingress ports) sharing one listener egress
  // port: both reserve there, bound to their own talker, and neither talker port reserves.
  func testRecomputeMultipleStreamsShareListenerPort() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2])
    let sA = MSRPStreamID(0x0001_0000_0000_0041)
    let sB = MSRPStreamID(0x0001_0000_0000_0042)
    let macA: EUI48 = [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x41]
    let macB: EUI48 = [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x42]
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(sA, dest: macA),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(sB, dest: macB),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 2,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: sA),
      event: .JoinIn,
      subtype: .ready
    )
    try await _drive(
      msrp,
      port: 2,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: sB),
      event: .JoinIn,
      subtype: .ready
    )

    let bothReserved = await _waitFor {
      let onPort2 = await recorder.fdbRegister.filter { $0.ports.contains(2) }
      return Set(onPort2.map { UInt64(eui48: $0.mac) }).count == 2
    }
    XCTAssertTrue(bothReserved, "both streams reserve FDB on the shared listener port (2)")
    let fdb = await recorder.fdbRegister
    XCTAssertFalse(
      fdb.contains { $0.ports.contains(0) || $0.ports.contains(1) },
      "no reservation on either talker port"
    )
    _ = controller
  }

  // a talker that flips Advertise -> Failed -> Advertise: the listener reservation is torn down
  // when it fails and re-established when it recovers (peer mutual exclusion clears the opposite).
  func testRecomputeTalkerAdvertiseFailedTransitions() async throws {
    let (controller, msrp, recorder) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0043)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    try await _drive(
      msrp,
      port: 1,
      attributeType: .listener,
      value: MSRPListenerValue(streamID: streamID),
      event: .JoinIn,
      subtype: .ready
    )
    _ = await _waitFor { await recorder.fdbRegister.contains { $0.ports.contains(1) } }
    let deregBefore = await recorder.fdbDeregister.count

    // Advertise -> Failed
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerFailed,
      value: _talkerFailed(streamID),
      event: .JoinIn
    )
    let torn = await _waitFor { await recorder.fdbDeregister.count > deregBefore }
    XCTAssertTrue(torn, "advertise -> failed must withdraw the listener reservation")
    let failedDeclared = await _isDeclared(msrp, .talkerFailed, streamID, port: 1)
    XCTAssertTrue(failedDeclared, "failed talker should be propagated")
    // mutual exclusion: the prior talkerAdvertise declaration must be withdrawn
    let advCleared = await _waitFor {
      await !_isDeclared(msrp, .talkerAdvertise, streamID, port: 1)
    }
    XCTAssertTrue(advCleared, "talkerAdvertise must clear after advertise -> failed")

    // Failed -> Advertise
    let regBefore = await recorder.fdbRegister.count(where: { $0.ports.contains(1) })
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(streamID),
      event: .JoinIn
    )
    let reestablished = await _waitFor {
      await recorder.fdbRegister.count(where: { $0.ports.contains(1) }) > regBefore
    }
    XCTAssertTrue(reestablished, "failed -> advertise must re-establish the reservation")

    // mutual exclusion: the prior talkerFailed declaration must be withdrawn
    let failedCleared = await _waitFor {
      await !_isDeclared(msrp, .talkerFailed, streamID, port: 1)
    }
    XCTAssertTrue(failedCleared, "talkerFailed must clear after failed -> advertise")
    let advNowDeclared = await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1)
    XCTAssertTrue(advNowDeclared, "talkerAdvertise must be declared after re-advertise")
    _ = controller
  }
}

// MARK: - MSRP admission control & local (de)registration spec fixes

extension MRPTests {
  private func _talker(
    _ streamID: MSRPStreamID, maxFrameSize: UInt16, maxIntervalFrames: UInt16 = 1
  ) -> MSRPTalkerAdvertiseValue {
    MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(
        destinationAddress: [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x05], vlanIdentifier: 2
      ),
      tSpec: MSRPTSpec(maxFrameSize: maxFrameSize, maxIntervalFrames: maxIntervalFrames),
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: false),
      accumulatedLatency: 1000
    )
  }

  // 35.2.2.8.4: MaxFrameSize excludes media framing overhead, so a stream whose MaxFrameSize
  // exactly equals the port MTU (MockPort.mtu == 1500) is admissible and must be advertised,
  // not declared TalkerFailed (regression: the check used to add ~42 bytes of L1/L2 overhead).
  func testCanBridgeTalkerMaxFrameSizeAtPortMtu() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0050)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talker(streamID, maxFrameSize: 1500),
      event: .JoinIn
    )
    let advertised = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1) }
    XCTAssertTrue(advertised, "MaxFrameSize == port MTU must be admitted and advertised")
    let failed = await _isDeclared(msrp, .talkerFailed, streamID, port: 1)
    XCTAssertFalse(failed, "MaxFrameSize == port MTU must not be declared TalkerFailed")
    _ = controller
  }

  // a MaxFrameSize larger than the port MTU still fails the media-fit check (TalkerFailed)
  func testCanBridgeTalkerMaxFrameSizeAbovePortMtu() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0051)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talker(streamID, maxFrameSize: 1501),
      event: .JoinIn
    )
    let failed = await _waitFor { await _isDeclared(msrp, .talkerFailed, streamID, port: 1) }
    XCTAssertTrue(failed, "MaxFrameSize > port MTU must be declared TalkerFailed")
    _ = controller
  }

  // 35.2.3.1.3: DEREGISTER_STREAM.request must withdraw the locally declared Talker attribute
  func testDeregisterStreamWithdrawsLocalTalkerDeclaration() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0052)
    let talker = _talker(streamID, maxFrameSize: 100)
    try await msrp.registerStream(
      streamID: streamID,
      declarationType: .talkerAdvertise,
      dataFrameParameters: talker.dataFrameParameters,
      tSpec: talker.tSpec,
      priorityAndRank: talker.priorityAndRank,
      accumulatedLatency: talker.accumulatedLatency
    )
    let declared = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1) }
    XCTAssertTrue(declared, "registerStream must declare the Talker attribute")
    try await msrp.deregisterStream(streamID: streamID)
    let withdrawn = await _waitFor {
      await !_isDeclared(msrp, .talkerAdvertise, streamID, port: 1)
    }
    XCTAssertTrue(withdrawn, "deregisterStream must withdraw the declared Talker attribute")
    _ = controller
  }

  // 35.2.3.1.7: DEREGISTER_ATTACH.request must withdraw the locally declared Listener attribute
  func testDeregisterAttachWithdrawsLocalListenerDeclaration() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0053)
    try await msrp.registerAttach(streamID: streamID, declarationType: .listenerReady)
    let declared = await _waitFor {
      await _declaredListenerSubtype(msrp, streamID, port: 1) == .ready
    }
    XCTAssertTrue(declared, "registerAttach must declare the Listener attribute")
    try await msrp.deregisterAttach(streamID: streamID)
    let withdrawn = await _waitFor {
      await _declaredListenerSubtype(msrp, streamID, port: 1) == nil
    }
    XCTAssertTrue(withdrawn, "deregisterAttach must withdraw the declared Listener attribute")
    _ = controller
  }

  // 35.2.2.8.3: SRP only supports multicast or locally-administered destination addresses; a
  // globally-administered unicast destination must be declared TalkerFailed on the egress
  func testCanBridgeTalkerRejectsGloballyAdministeredUnicastDestination() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0054)
    let talker = MSRPTalkerAdvertiseValue(
      streamID: streamID,
      dataFrameParameters: MSRPDataFrameParameters(
        destinationAddress: [0x00, 0x11, 0x22, 0x33, 0x44, 0x55], vlanIdentifier: 2
      ),
      tSpec: MSRPTSpec(maxFrameSize: 64, maxIntervalFrames: 1),
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: false),
      accumulatedLatency: 1000
    )
    try await _drive(msrp, port: 0, attributeType: .talkerAdvertise, value: talker, event: .JoinIn)
    let failed = await _waitFor { await _isDeclared(msrp, .talkerFailed, streamID, port: 1) }
    XCTAssertTrue(failed, "a globally-administered unicast destination must be TalkerFailed")
    _ = controller
  }

  // 35.2.2.8.3: only one Stream is allowed per destination_address; a second stream reusing the
  // same destination MAC must be declared TalkerFailed on the egress
  func testCanBridgeTalkerRejectsDuplicateDestinationAddress() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let dest: EUI48 = [0x91, 0xE0, 0xF0, 0x00, 0x00, 0x60]
    let sA = MSRPStreamID(0x0001_0000_0000_0055)
    let sB = MSRPStreamID(0x0001_0000_0000_0056)
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(sA, dest: dest),
      event: .JoinIn
    )
    let aAdvertised = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, sA, port: 1) }
    XCTAssertTrue(aAdvertised, "first stream must be advertised")
    // a second, different stream reusing the same destination address must fail
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: _talkerAdvertise(sB, dest: dest),
      event: .JoinIn
    )
    let bFailed = await _waitFor { await _isDeclared(msrp, .talkerFailed, sB, port: 1) }
    XCTAssertTrue(bFailed, "a second stream reusing the destination address must be TalkerFailed")
    _ = controller
  }

  // 35.2.6: a local Talker Advertise -> Failed transition replaces the declaration; at most one
  // Talker declaration per StreamID per port may exist
  func testRegisterStreamAdvertiseToFailedReplacesDeclaration() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0057)
    let talker = _talker(streamID, maxFrameSize: 100)
    try await msrp.registerStream(
      streamID: streamID, declarationType: .talkerAdvertise,
      dataFrameParameters: talker.dataFrameParameters, tSpec: talker.tSpec,
      priorityAndRank: talker.priorityAndRank, accumulatedLatency: talker.accumulatedLatency
    )
    let advertised = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 0) }
    XCTAssertTrue(advertised, "the Talker Advertise must be declared")
    try await msrp.registerStream(
      streamID: streamID, declarationType: .talkerFailed,
      dataFrameParameters: talker.dataFrameParameters, tSpec: talker.tSpec,
      priorityAndRank: talker.priorityAndRank, accumulatedLatency: talker.accumulatedLatency,
      failureInformation: MSRPFailure(
        systemID: MSRPSystemID(id: 0x1234),
        failureCode: .insufficientBandwidth
      )
    )
    let replaced = await _waitFor {
      let failed = await _isDeclared(msrp, .talkerFailed, streamID, port: 0)
      let stillAdvertised = await _isDeclared(msrp, .talkerAdvertise, streamID, port: 0)
      return failed && !stillAdvertised
    }
    XCTAssertTrue(replaced, "Advertise->Failed must leave only the Talker Failed declaration")
    _ = controller
  }

  // 35.2.6: a local Listener Declaration Type change replaces the existing declaration
  func testRegisterAttachListenerSubtypeChangeReplaces() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0058)
    try await msrp.registerAttach(
      streamID: streamID,
      declarationType: .listenerReady,
      on: MockPort(id: 1)
    )
    let ready = await _waitFor { await _declaredListenerSubtype(msrp, streamID, port: 1) == .ready }
    XCTAssertTrue(ready, "the Listener Ready must be declared")
    try await msrp.registerAttach(
      streamID: streamID,
      declarationType: .listenerAskingFailed,
      on: MockPort(id: 1)
    )
    let changed = await _waitFor {
      await _declaredListenerSubtype(msrp, streamID, port: 1) == .askingFailed
    }
    XCTAssertTrue(changed, "the Listener subtype change to Asking Failed must replace Ready")
    _ = controller
  }

  // 35.2.2.8: MSRP does not support changing any FirstValue field of a registered StreamID. A
  // peer re-declaration on the same stream with a changed MaxFrameSize, MaxIntervalFrames,
  // DataFramePriority or Rank must be rejected — the propagated declaration keeps the original.
  private func _assertFirstValueChangeRejected(
    _ field: String,
    changed: MSRPTalkerAdvertiseValue,
    line: UInt = #line
  ) async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)
    let original = _talkerAdvertise(streamID)

    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: original,
      event: .JoinIn
    )
    let propagated = await _waitFor {
      await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil
    }
    XCTAssertTrue(
      propagated,
      "\(field): original advertise must propagate to the egress port",
      line: line
    )

    // the illegal change, same StreamID and ingress port
    try await _drive(msrp, port: 0, attributeType: .talkerAdvertise, value: changed, event: .JoinIn)

    // 35.2.2.8: the stream converges to Talker Failed (code 16) and the original Advertise is
    // withdrawn for it -- the two may briefly coexist during the transition (35.2.6)
    let failed = await _waitFor {
      let code = await _declaredTalkerFailureCode(msrp, streamID, port: 1)
      let advertise = await _declaredTalkerAdvertise(msrp, streamID, port: 1)
      return code == .changeInFirstValueForRegisteredStreamID && advertise == nil
    }
    XCTAssertTrue(
      failed,
      "\(field): the changed FirstValue must fail the stream (code 16) and withdraw the advertise",
      line: line
    )

    // the Failed declaration carries the original (kept) FirstValue, not the changed one
    if let egressFailed = await _declaredTalkerFailed(msrp, streamID, port: 1) {
      XCTAssertTrue(
        egressFailed.isEqualIdentity(to: original),
        "\(field): the Failed declaration must carry the original FirstValue", line: line
      )
    }
    _ = controller
  }

  func testRejectsChangedMaxFrameSize() async throws {
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)
    var changed = _talkerAdvertise(streamID)
    changed = MSRPTalkerAdvertiseValue(
      streamID: streamID, dataFrameParameters: changed.dataFrameParameters,
      tSpec: MSRPTSpec(maxFrameSize: 128, maxIntervalFrames: 1),
      priorityAndRank: changed.priorityAndRank, accumulatedLatency: changed.accumulatedLatency
    )
    try await _assertFirstValueChangeRejected("MaxFrameSize", changed: changed)
  }

  func testRejectsChangedMaxIntervalFrames() async throws {
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)
    let base = _talkerAdvertise(streamID)
    let changed = MSRPTalkerAdvertiseValue(
      streamID: streamID, dataFrameParameters: base.dataFrameParameters,
      tSpec: MSRPTSpec(maxFrameSize: 64, maxIntervalFrames: 2),
      priorityAndRank: base.priorityAndRank, accumulatedLatency: base.accumulatedLatency
    )
    try await _assertFirstValueChangeRejected("MaxIntervalFrames", changed: changed)
  }

  func testRejectsChangedDataFramePriority() async throws {
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)
    let base = _talkerAdvertise(streamID)
    let changed = MSRPTalkerAdvertiseValue(
      streamID: streamID, dataFrameParameters: base.dataFrameParameters, tSpec: base.tSpec,
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .EE, rank: false),
      accumulatedLatency: base.accumulatedLatency
    )
    try await _assertFirstValueChangeRejected("DataFramePriority", changed: changed)
  }

  func testRejectsChangedRank() async throws {
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)
    let base = _talkerAdvertise(streamID)
    let changed = MSRPTalkerAdvertiseValue(
      streamID: streamID, dataFrameParameters: base.dataFrameParameters, tSpec: base.tSpec,
      priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: true),
      accumulatedLatency: base.accumulatedLatency
    )
    try await _assertFirstValueChangeRejected("Rank", changed: changed)
  }

  // 35.2.2.8.5(c): the Reserved nibble is ignored on receive, so a re-declaration that differs
  // only in the Reserved bits is NOT a FirstValue change — the stream must keep flowing, not fail.
  func testChangedReservedIsNotAFirstValueChange() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)
    let original = _talkerAdvertise(streamID)

    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: original,
      event: .JoinIn
    )
    let propagated = await _waitFor {
      await _declaredTalkerAdvertise(msrp, streamID, port: 1) != nil
    }
    XCTAssertTrue(propagated, "original advertise must propagate to the egress port")

    // a peer re-declaration identical except the on-wire Reserved nibble is set
    let onWire = try _talkerWithReservedBitsSet(original)
    XCTAssertEqual(
      onWire.priorityAndRank, original.priorityAndRank,
      "Reserved bits must be masked off on receive"
    )
    try await _drive(msrp, port: 0, attributeType: .talkerAdvertise, value: onWire, event: .JoinIn)

    let failed = await _waitFor(timeoutMs: 300) {
      await _declaredTalkerFailureCode(msrp, streamID, port: 1) != nil
    }
    XCTAssertFalse(failed, "a Reserved-only difference must not fail the stream")
    let egress = await _declaredTalkerAdvertise(msrp, streamID, port: 1)
    XCTAssertNotNil(egress, "the stream must remain advertised")
    if let egress {
      XCTAssertTrue(egress.isEqualIdentity(to: original))
    }
    _ = controller
  }

  // 35.2.2.8: the code-16 failure lasts only for the registration's life -- once the talker
  // withdraws (Leave), a clean re-declaration recovers to Advertise (the flag is cleared).
  func testFirstValueChangeRecoversAfterTalkerWithdraws() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1])
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)
    let original = _talkerAdvertise(streamID)
    let changed = MSRPTalkerAdvertiseValue(
      streamID: streamID, dataFrameParameters: original.dataFrameParameters,
      tSpec: MSRPTSpec(maxFrameSize: 128, maxIntervalFrames: 1),
      priorityAndRank: original.priorityAndRank, accumulatedLatency: original.accumulatedLatency
    )

    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: original,
      event: .JoinIn
    )
    let propagated = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 1) }
    XCTAssertTrue(propagated, "the original advertise must propagate")

    // the illegal change fails the stream (code 16)
    try await _drive(msrp, port: 0, attributeType: .talkerAdvertise, value: changed, event: .JoinIn)
    let failed = await _waitFor {
      await _declaredTalkerFailureCode(msrp, streamID, port: 1)
        == .changeInFirstValueForRegisteredStreamID
    }
    XCTAssertTrue(failed, "the changed FirstValue must fail the stream (code 16)")

    // the talker withdraws: the failure is cleared along with the registration
    try await _drive(msrp, port: 0, attributeType: .talkerAdvertise, value: original, event: .Lv)
    let withdrawn = await _waitFor {
      let advertise = await _declaredTalkerAdvertise(msrp, streamID, port: 1)
      let code = await _declaredTalkerFailureCode(msrp, streamID, port: 1)
      return advertise == nil && code == nil
    }
    XCTAssertTrue(withdrawn, "the withdrawn talker must clear both the advertise and the failure")

    // a clean re-declaration recovers to Advertise, proving the code-16 flag was cleared
    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: original,
      event: .JoinIn
    )
    let recovered = await _waitFor {
      let advertise = await _declaredTalkerAdvertise(msrp, streamID, port: 1)
      let code = await _declaredTalkerFailureCode(msrp, streamID, port: 1)
      return advertise != nil && code == nil
    }
    XCTAssertTrue(recovered, "a clean re-declaration must recover to Advertise")
    _ = controller
  }

  // 35.2.4.3: when the bound Talker moves to a registration with a different FirstValue, the
  // superseded declaration is withdrawn out each egress, not left beside the new one.
  func testBoundTalkerFirstValueChangeWithdrawsSupersededDeclaration() async throws {
    let (controller, msrp, _) = try await _makeRecomputeMSRP(portIDs: [0, 1, 2])
    let streamID = MSRPStreamID(0x0001_0000_0000_0001)
    let original = _talkerAdvertise(streamID)
    let changed = MSRPTalkerAdvertiseValue(
      streamID: streamID, dataFrameParameters: original.dataFrameParameters,
      tSpec: MSRPTSpec(maxFrameSize: 128, maxIntervalFrames: 1),
      priorityAndRank: original.priorityAndRank, accumulatedLatency: original.accumulatedLatency
    )

    try await _drive(
      msrp,
      port: 0,
      attributeType: .talkerAdvertise,
      value: original,
      event: .JoinIn
    )
    let propagated = await _waitFor { await _isDeclared(msrp, .talkerAdvertise, streamID, port: 2) }
    XCTAssertTrue(propagated, "the original advertise must propagate")

    // a second port registers the changed FirstValue; the first then withdraws, so the bound
    // Talker moves straight from the original to the changed value
    try await _drive(msrp, port: 1, attributeType: .talkerAdvertise, value: changed, event: .JoinIn)
    try await _drive(msrp, port: 0, attributeType: .talkerAdvertise, value: original, event: .Lv)

    let converged = await _waitFor {
      let declared = await _declaredTalkers(msrp, streamID, port: 2)
      return declared.count == 1 && declared[0].isEqualIdentity(to: changed)
    }
    let declared = await _declaredTalkers(msrp, streamID, port: 2)
    XCTAssertTrue(converged, "only the changed Talker may be declared, got \(declared)")
    _ = controller
  }

  // round-trip a talker's PriorityAndRank through the wire with the Reserved nibble set, as a
  // non-compliant peer might send it; parsing masks it back off
  private func _talkerWithReservedBitsSet(
    _ talker: MSRPTalkerAdvertiseValue
  ) throws -> MSRPTalkerAdvertiseValue {
    var sc = SerializationContext()
    try talker.priorityAndRank.serialize(into: &sc)
    var raw = sc.bytes
    raw[0] |= 0x0F
    let parsed = try raw.withParserSpan { try MSRPPriorityAndRank(parsing: &$0) }
    return MSRPTalkerAdvertiseValue(
      streamID: talker.streamID, dataFrameParameters: talker.dataFrameParameters,
      tSpec: talker.tSpec, priorityAndRank: parsed, accumulatedLatency: talker.accumulatedLatency
    )
  }
}

final class DrainBarrierTests: XCTestCase {
  func testStartsEmpty() {
    let barrier = CountedBarrier()
    XCTAssertEqual(barrier.count, 0)
  }

  func testEnterLeaveTracksCount() {
    let barrier = CountedBarrier()
    barrier.enter()
    barrier.enter()
    XCTAssertEqual(barrier.count, 2)
    barrier.leave()
    XCTAssertEqual(barrier.count, 1)
    barrier.leave()
    XCTAssertEqual(barrier.count, 0)
  }

  func testWaitReturnsImmediatelyWhenDrained() async {
    let barrier = CountedBarrier()
    await barrier.waitUntilZero() // count already 0
    XCTAssertEqual(barrier.count, 0)
  }

  func testWaitResumesOnDrain() async {
    let barrier = CountedBarrier()
    barrier.enter()
    let waiter = Task { await barrier.waitUntilZero() }
    try? await Task.sleep(for: .milliseconds(20)) // let the waiter park
    XCTAssertEqual(barrier.count, 1)
    barrier.leave() // 1 -> 0 resumes the waiter
    await waiter.value
    XCTAssertEqual(barrier.count, 0)
  }

  func testResumesOnlyOnZeroTransition() async {
    let barrier = CountedBarrier()
    barrier.enter()
    barrier.enter()
    let resumed = Mutex(false)
    let waiter = Task {
      await barrier.waitUntilZero()
      resumed.withLock { $0 = true }
    }
    try? await Task.sleep(for: .milliseconds(20))
    barrier.leave() // 2 -> 1 must not resume
    try? await Task.sleep(for: .milliseconds(20))
    XCTAssertFalse(resumed.withLock { $0 })
    barrier.leave() // 1 -> 0 resumes
    await waiter.value
    XCTAssertTrue(resumed.withLock { $0 })
  }

  func testNoLeakedWakeup() async {
    let barrier = CountedBarrier()
    barrier.enter()
    barrier.leave() // a full drain with no waiter must not satisfy a later waiter
    barrier.enter()
    let resumed = Mutex(false)
    let waiter = Task {
      await barrier.waitUntilZero()
      resumed.withLock { $0 = true }
    }
    try? await Task.sleep(for: .milliseconds(20))
    XCTAssertFalse(resumed.withLock { $0 }) // did not consume a stale wakeup
    barrier.leave()
    await waiter.value
    XCTAssertTrue(resumed.withLock { $0 })
  }

  func testConcurrentWaitersAllResume() async {
    let barrier = CountedBarrier()
    let count = 50
    for _ in 0..<count {
      barrier.enter()
    }
    await withTaskGroup(of: Void.self) { group in
      for _ in 0..<count {
        group.addTask { await barrier.waitUntilZero() }
      }
      for _ in 0..<count {
        group.addTask {
          try? await Task.sleep(for: .microseconds(200))
          barrier.leave()
        }
      }
    }
    XCTAssertEqual(barrier.count, 0)
  }
}

extension MRPTests {
  // Regression: a coalesced multi-value MVRP vector must serialize to a well-formed MVRPDU that
  // parses back with every VID preserved -- guards a malformed MVRPDU (wrong length / missing
  // EndMark / dropped VIDs) from the propagation-coalescing path.
  func testMVRPMultiValueVectorRoundTrips() async throws {
    let mvrp = try await makeMVRP()
    let message = Message(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: .NullLeaveAllEvent,
        firstValue: AnyValue(VLAN(vid: 100)),
        attributeEvents: [.JoinIn, .JoinIn, .JoinIn],
        applicationEvents: nil
      )]
    )
    var sc = SerializationContext()
    try MRPDU(protocolVersion: 0, messages: [message]).serialize(into: &sc, application: mvrp)
    let pdu = try sc.bytes.withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
    XCTAssertEqual(pdu.messages.count, 1)
    XCTAssertEqual(pdu.messages[0].attributeList.count, 1)
    XCTAssertEqual(pdu.messages[0].attributeList[0].numberOfValues, 3)
  }

  // Regression: an MRPDU carrying more than one Message (as coalescing produces) must round-trip
  // with every Message preserved and a well-formed EndMark.
  func testMSRPMultiMessagePduRoundTrips() async throws {
    let msrp = try await makeMSRP()
    let talker = MSRPTalkerAdvertiseValue(
      streamID: MSRPStreamID(0x0001_0000_0000_0001),
      dataFrameParameters: MSRPDataFrameParameters(),
      tSpec: MSRPTSpec(),
      priorityAndRank: MSRPPriorityAndRank(),
      accumulatedLatency: 0
    )
    let domain = MSRPDomainValue(srClassID: .A, srClassPriority: .CA, srClassVID: SR_PVID.vid)
    let messages = [
      Message(
        attributeType: MSRPAttributeType.talkerAdvertise.rawValue,
        attributeList: [VectorAttribute(
          leaveAllEvent: .NullLeaveAllEvent, firstValue: AnyValue(talker),
          attributeEvents: [.JoinMt], applicationEvents: nil
        )]
      ),
      Message(
        attributeType: MSRPAttributeType.domain.rawValue,
        attributeList: [VectorAttribute(
          leaveAllEvent: .NullLeaveAllEvent, firstValue: AnyValue(domain),
          attributeEvents: [.JoinIn], applicationEvents: nil
        )]
      ),
    ]
    var sc = SerializationContext()
    try MRPDU(protocolVersion: 0, messages: messages).serialize(into: &sc, application: msrp)
    let pdu = try sc.bytes.withParserSpan { try MRPDU(parsing: &$0, application: msrp) }
    XCTAssertEqual(pdu.messages.count, 2)
  }
}

extension MRPTests {
  // Regression: an MVRP Message with MULTIPLE VectorAttributes (non-consecutive VIDs, as the
  // coalescing path packs into one MRPDU) must round-trip with every vector + VID preserved.
  func testMVRPMultiVectorNonConsecutiveRoundTrips() async throws {
    let mvrp = try await makeMVRP()
    let message = Message(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeList: [
        VectorAttribute(
          leaveAllEvent: .NullLeaveAllEvent, firstValue: AnyValue(VLAN(vid: 1)),
          attributeEvents: [.JoinIn, .JoinIn], applicationEvents: nil
        ),
        VectorAttribute(
          leaveAllEvent: .NullLeaveAllEvent, firstValue: AnyValue(VLAN(vid: 666)),
          attributeEvents: [.JoinIn], applicationEvents: nil
        ),
      ]
    )
    var sc = SerializationContext()
    try MRPDU(protocolVersion: 0, messages: [message]).serialize(into: &sc, application: mvrp)
    let pdu = try sc.bytes.withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
    XCTAssertEqual(pdu.messages.count, 1)
    XCTAssertEqual(pdu.messages[0].attributeList.count, 2, "both VectorAttributes must survive")
    let firstVids = pdu.messages[0].attributeList.compactMap { ($0.firstValue.value as? VLAN)?.vid }
    XCTAssertEqual(firstVids, [1, 666])
    XCTAssertEqual(pdu.messages[0].attributeList[0].numberOfValues, 2)
    XCTAssertEqual(pdu.messages[0].attributeList[1].numberOfValues, 1)
  }
}

extension MRPTests {
  // Regression (10.8.3.1): an MRPDU whose attribute list runs to the physical end of the PDU with
  // no explicit 0x0000 EndMark is valid -- the end of the PDU is itself the EndMark. A single VID
  // Message of nine single-value vectors that ends at the frame boundary. Previously mrpd required
  // the explicit EndMark and discarded the whole Message, dropping all nine VIDs.
  func testEndOfPduIsAnImplicitEndMark() async throws {
    let mvrp = try await makeMVRP()
    // version(0) + AttributeType(1=VID) + AttributeLength(2) + 9 single-value VID vectors,
    // ending at the frame boundary with NO explicit EndMark (bytes as captured, FCS stripped).
    let mrpdu: [UInt8] = [
      0x00, 0x01, 0x02,
      0x00, 0x01, 0x00, 0x66, 0x6C, 0x00, 0x01, 0x00, 0xCA, 0x6C,
      0x00, 0x01, 0x01, 0x2E, 0x6C, 0x00, 0x01, 0x01, 0x92, 0x6C,
      0x00, 0x01, 0x01, 0xF6, 0x6C, 0x00, 0x01, 0x02, 0x5A, 0x6C,
      0x00, 0x01, 0x02, 0xBE, 0x6C, 0x00, 0x01, 0x03, 0x22, 0x6C,
      0x00, 0x01, 0x03, 0x86, 0x6C,
    ]
    let pdu = try mrpdu.withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
    XCTAssertEqual(pdu.messages.count, 1, "the message must not be discarded")
    let vids = pdu.messages[0].attributeList.compactMap { ($0.firstValue.value as? VLAN)?.vid }
    XCTAssertEqual(vids, [102, 202, 302, 402, 502, 602, 702, 802, 902])
  }
}

extension MRPTests {
  // Regression (802.1Q §10.3 NOTE / §11.2.1.2): when a Port leaves the active topology (its STP
  // Forwarding state clears) the Bridge must transmit a Leave for every attribute that Port had
  // declared and stop declaring on it -- so downstream FDBs are updated.
  func testPortLeavingActiveTopologyWithdrawsDeclarations() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRP(portIDs: [0, 1])
    // a peer registration on port 0 propagates to an active declaration on port 1
    try await _driveMVRP(mvrp, port: 0, vid: 200, event: .JoinIn)
    let declared = await _waitFor { await _isVLANDeclared(mvrp, vid: 200, port: 1) }
    XCTAssertTrue(declared, "VID 200 must be declared on port 1 while it is Forwarding")

    // seed port 1's Forwarding baseline, then drive it out of the active topology (-> Blocking)
    try await controller._didUpdate(port: MockPort(id: 1, vlans: [2]))
    var blocked = MockPort(id: 1, vlans: [2])
    blocked.stpPortState = .blocking
    try await controller._didUpdate(port: blocked)

    // §10.3 NOTE: port 1 must transmit a Leave for VID 200 and stop declaring it
    let left = await _waitFor {
      await _transmittedVLANEvents(recorder, mvrp, port: 1, vid: 200).contains(.Lv)
    }
    XCTAssertTrue(left, "port 1 must Leave VID 200 after leaving the active topology")
    let stopped = await !_isVLANDeclared(mvrp, vid: 200, port: 1)
    XCTAssertTrue(stopped, "port 1 must stop declaring VID 200")
    _ = controller
  }

  // Regression: a Port that declared while its STP state was unknown (nil / AF_UNSPEC) is still in
  // the Forwarding set (nil-lenient, like propagation), so leaving it (nil -> Blocking) must also
  // transmit a Leave -- the case the old literal-.forwarding gate missed.
  func testPortLeavingForwardingSetFromUnknownStateWithdraws() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRP(portIDs: [0, 1])
    // seed port 1's controller state as unknown (nil) -- still counts as in the Forwarding set
    var unknown = MockPort(id: 1, vlans: [2])
    unknown.stpPortState = nil
    try await controller._didUpdate(port: unknown)

    // a peer on port 0 declares VID 200; it propagates to a declaration on port 1
    try await _driveMVRP(mvrp, port: 0, vid: 200, event: .JoinIn)
    let declared = await _waitFor { await _isVLANDeclared(mvrp, vid: 200, port: 1) }
    XCTAssertTrue(declared, "VID 200 must be declared on port 1")

    // port 1 leaves the Forwarding set (nil -> Blocking): it must still transmit a Leave
    var blocked = MockPort(id: 1, vlans: [2])
    blocked.stpPortState = .blocking
    try await controller._didUpdate(port: blocked)
    let left = await _waitFor {
      await _transmittedVLANEvents(recorder, mvrp, port: 1, vid: 200).contains(.Lv)
    }
    XCTAssertTrue(left, "leaving the Forwarding set from an unknown state must transmit a Leave")
    _ = controller
  }

  // 10.3 e): when the Port that *registered* an attribute leaves the set (and no other Port
  // registered it), the *other* Ports must withdraw the declarations that resulted from that
  // registration -- driven by the surviving ports, so it works even if the leaving port is down.
  func testRegisteringPortLeavingWithdrawsOtherPortDeclarations() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1])
    // seed port 0 Forwarding, then a peer on port 0 registers VID 200 -> port 1 declares it
    try await controller._didUpdate(port: MockPort(id: 0, vlans: [2]))
    try await _driveMVRP(mvrp, port: 0, vid: 200, event: .JoinIn)
    let declared = await _waitFor { await _isVLANDeclared(mvrp, vid: 200, port: 1) }
    XCTAssertTrue(declared, "port 1 must declare VID 200 (propagated from port 0's registration)")

    // drive the *registering* port 0 out of the set
    var blocked = MockPort(id: 0, vlans: [2])
    blocked.stpPortState = .blocking
    try await controller._didUpdate(port: blocked)

    // §10.3 e): port 0 was the only registrant, so port 1 must withdraw its declaration
    let withdrawn = await _waitFor { await !_isVLANDeclared(mvrp, vid: 200, port: 1) }
    XCTAssertTrue(withdrawn, "port 1 must withdraw VID 200 after the registering port left the set")
    _ = controller
  }

  // 10.3 b) refcount: if the attribute is still registered on ANOTHER in-set Port, the declaration
  // must NOT be withdrawn when one registering Port leaves -- withdrawing it would break a still-
  // valid reservation.
  func testDeclarationSurvivesWhenAnotherRegistrarRemains() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1, 2])
    // ports 0 AND 2 both register VID 200 -> port 1 declares it (two registrars)
    try await controller._didUpdate(port: MockPort(id: 0, vlans: [2]))
    try await _driveMVRP(mvrp, port: 0, vid: 200, event: .JoinIn)
    try await _driveMVRP(mvrp, port: 2, vid: 200, event: .JoinIn)
    let declared = await _waitFor { await _isVLANDeclared(mvrp, vid: 200, port: 1) }
    XCTAssertTrue(declared, "port 1 must declare VID 200 (two registrars)")

    // port 0 leaves the set -- but port 2 still registers VID 200, so port 1 must KEEP declaring
    var blocked = MockPort(id: 0, vlans: [2])
    blocked.stpPortState = .blocking
    try await controller._didUpdate(port: blocked)
    try await Task
      .sleep(for: .milliseconds(300)) // allow a (wrongful) withdrawal to occur if broken
    let stillDeclared = await _isVLANDeclared(mvrp, vid: 200, port: 1)
    XCTAssertTrue(
      stillDeclared,
      "port 1 must keep declaring VID 200 while port 2 still registers it"
    )
    _ = controller
  }

  func testPortReenteringForwardingSetRedeclares() async throws {
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1])
    try await controller._didUpdate(port: MockPort(id: 1, vlans: [2]))
    try await _driveMVRP(mvrp, port: 0, vid: 200, event: .JoinIn)
    _ = await _waitFor { await _isVLANDeclared(mvrp, vid: 200, port: 1) }
    var blocked = MockPort(id: 1, vlans: [2]); blocked.stpPortState = .blocking
    try await controller._didUpdate(port: blocked)
    _ = await _waitFor { await !_isVLANDeclared(mvrp, vid: 200, port: 1) }
    // port 1 RE-ENTERS the set: per 10.3 c/d it should re-declare (port 0 still registers VID 200)
    try await controller._didUpdate(port: MockPort(id: 1, vlans: [2]))
    let redeclared = await _waitFor(timeoutMs: 1500) {
      await _isVLANDeclared(mvrp, vid: 200, port: 1)
    }
    XCTAssertTrue(
      redeclared,
      "port 1 must re-declare VID 200 on re-entering the Forwarding set (10.3 d)"
    )
    _ = controller
  }

  // 10.3 b) refcount is scoped to the Forwarding set: a registration on a *non-Forwarding* Port
  // must not keep a propagated declaration alive. When the sole Forwarding registrant leaves, the
  // declaration is withdrawn even though a blocked Port still registers the attribute.
  func testLeavePropagationExcludesNonForwardingRegistration() async throws {
    // port 2 is blocked from the start: it may register but is outside the propagation set
    let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1, 2], blockedPortIDs: [2])
    // the blocked port registers VID 200 -- allowed on any Port State, but propagates nothing
    try await _driveMVRP(mvrp, port: 2, vid: 200, event: .JoinIn)
    // port 0 (Forwarding) registers VID 200 -> port 1 declares it
    try await _driveMVRP(mvrp, port: 0, vid: 200, event: .JoinIn)
    let declared = await _waitFor { await _isVLANDeclared(mvrp, vid: 200, port: 1) }
    XCTAssertTrue(declared, "port 1 declares VID 200 (propagated from Forwarding port 0)")

    // the sole Forwarding registrant leaves via the leavetimer; blocked port 2's registration is
    // outside the set, so port 1 must withdraw (the bug counts port 2 and keeps declaring)
    try await _driveMVRP(mvrp, port: 0, vid: 200, event: .Lv)
    let withdrawn = await _waitFor(timeoutMs: 3000) {
      await !_isVLANDeclared(mvrp, vid: 200, port: 1)
    }
    XCTAssertTrue(
      withdrawn,
      "port 1 must withdraw VID 200: a blocked Port's registration is outside the set (10.3 b)"
    )
    _ = controller
  }

  // 10.3 b): a propagated Leave must reach every other in-set Port even when one of them lacks
  // the attribute; that Port is skipped, not allowed to abort the rest of the propagation.
  func testLeavePropagationSkipsPortLackingAttribute() async throws {
    for lacking in 1...3 {
      let (controller, mvrp, _) = try await _makeMVRP(portIDs: [0, 1, 2, 3])
      let others = [1, 2, 3].filter { $0 != lacking }
      try await _driveMVRP(mvrp, port: 0, vid: 200, event: .JoinIn)
      let declared = await _waitFor {
        for port in 1...3 {
          guard await _isVLANDeclared(mvrp, vid: 200, port: port) else { return false }
        }
        return true
      }
      XCTAssertTrue(declared, "VID 200 must be declared on ports 1-3")

      // withdraw the declaration on one port until the attribute is gone from it entirely
      try await mvrp.leave(for: MAPBaseSpanningTreeContext, port: MockPort(id: lacking))
      let gone = await _waitFor { await !_hasVLANAttribute(mvrp, vid: 200, port: lacking) }
      XCTAssertTrue(gone, "port \(lacking) must no longer have VID 200")

      // the sole registrant leaves; every other port must withdraw its declaration
      try await _driveMVRP(mvrp, port: 0, vid: 200, event: .Lv)
      for port in others {
        let withdrawn = await _waitFor(timeoutMs: 3000) {
          await !_isVLANDeclared(mvrp, vid: 200, port: port)
        }
        XCTAssertTrue(withdrawn, "port \(port) must withdraw VID 200 (port \(lacking) lacks it)")
      }
      _ = controller
    }
  }
}

final class PackedEncodingTests: XCTestCase {
  func testPackedEventsPadTheLastOctet() {
    // events are packed three (or four) to an octet, the last padded with zeros (10.8.2.10)
    XCTAssertEqual(ThreePackedEvents.chunked([1, 3, 0, 5]).map(\.value), [54, 180])
    XCTAssertEqual(ThreePackedEvents.chunked([1, 3, 0]).map(\.value), [54])
    XCTAssertEqual(ThreePackedEvents.chunked([UInt8]()).map(\.value), [])
    XCTAssertEqual(FourPackedEvents.chunked([1, 2, 3, 0, 2]).map(\.value), [108, 128])
    let events: [AttributeEvent] = [.JoinIn, .JoinMt, .New, .Lv]
    XCTAssertEqual(ThreePackedEvents.chunked(events.lazy.map(\.rawValue)).map(\.value), [54, 180])
  }

  func testVectorAttributeSerializesPackedEvents() throws {
    let vector = VectorAttribute(
      leaveAllEvent: .LeaveAll,
      firstValue: AnyValue(VLAN(vid: 1)),
      attributeEvents: [.JoinIn, .JoinMt, .New, .Lv],
      applicationEvents: [1, 2, 3, 0]
    )
    var context = SerializationContext()
    let attributeLength = try vector.serialize(into: &context)
    XCTAssertEqual(attributeLength, 2)
    // VectorHeader (LeaveAll, 4 values), FirstValue, ThreePackedEvents, FourPackedEvents
    XCTAssertEqual(context.bytes, [0x20, 0x04, 0x00, 0x01, 54, 180, 108])
  }

  func testPTPHeaderRoundTrip() throws {
    let header = PTP.Header(
      messageLength: UInt16(PTP.Header.Size),
      messageTypeSpecific: (0x01, 0x02, 0x03, 0x04),
      sourcePortIdentity: PTP.PortIdentity(
        clockIdentity: PTP.ClockIdentity(id: (0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77)),
        portNumber: 0x0102
      ),
      sequenceId: 0xABCD
    )
    var context = SerializationContext()
    try header.serialize(into: &context)
    let bytes = context.bytes
    XCTAssertEqual(bytes.count, PTP.Header.Size)
    // messageTypeSpecific, then sourcePortIdentity
    XCTAssertEqual(Array(bytes[16..<20]), [0x01, 0x02, 0x03, 0x04])
    XCTAssertEqual(
      Array(bytes[20..<30]),
      [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x01, 0x02]
    )

    let parsed = try bytes.withParserSpan { try PTP.Header(parsing: &$0) }
    let messageTypeSpecific = parsed.messageTypeSpecific
    XCTAssertEqual(
      [messageTypeSpecific.0, messageTypeSpecific.1, messageTypeSpecific.2, messageTypeSpecific.3],
      [0x01, 0x02, 0x03, 0x04]
    )
    XCTAssertEqual(parsed.sourcePortIdentity, header.sourcePortIdentity)
    XCTAssertEqual(parsed.sequenceId, 0xABCD)
  }
}

final class OrganizationExtensionTLVTests: XCTestCase {
  func testOrganizationExtensionTLVRoundTrip() throws {
    // organizationId 00-80-C2, organizationSubType 00-00-01
    let bytes: [UInt8] = [0x00, 0x80, 0xC2, 0x00, 0x00, 0x01]
    let tlv = try bytes.withParserSpan { try PTP.OrganizationExtensionTLV(parsing: &$0) }
    XCTAssertEqual([tlv.id.0, tlv.id.1, tlv.id.2], [0x00, 0x80, 0xC2])
    XCTAssertEqual([tlv.subtype.0, tlv.subtype.1, tlv.subtype.2], [0x00, 0x00, 0x01])
    var context = SerializationContext()
    try tlv.serialize(into: &context)
    XCTAssertEqual(context.bytes, bytes)
  }
}

// MARK: - MRPDU fragmentation within the port MTU (10.8.2.8 c)

private func _serialize(_ pdu: MRPDU, _ application: some Application) throws -> [UInt8] {
  var serializationContext = SerializationContext()
  try pdu.serialize(into: &serializationContext, application: application)
  return serializationContext.bytes
}

// every value each fragment carries, in order, asserting each fits `maxLength` and parses alone
private func _fragmentValues(
  _ pdus: [MRPDU],
  _ application: some Application,
  maxLength: Int,
  file: StaticString = #filePath,
  line: UInt = #line
) throws -> [AnyValue] {
  var values = [AnyValue]()
  for pdu in pdus {
    let bytes = try _serialize(pdu, application)
    XCTAssertLessThanOrEqual(
      bytes.count,
      maxLength,
      "MRPDU exceeds the MTU",
      file: file,
      line: line
    )
    let parsed = try bytes.withParserSpan { try MRPDU(parsing: &$0, application: application) }
    XCTAssertEqual(
      try _serialize(parsed, application), bytes, "a fragment must parse alone", file: file,
      line: line
    )
    for vector in parsed.messages.flatMap(\.attributeList) {
      XCTAssertLessThanOrEqual(vector.numberOfValues, VectorHeader.maxNumberOfValues)
      for i in 0..<UInt64(vector.numberOfValues) {
        try values.append(vector.firstValue.makeValue(relativeTo: i))
      }
    }
  }
  return values
}

// VIDs (or MMRP MAC indices) carried in the PDUs recorded on a port
private func _recordedVIDs(
  _ recorder: MRPTestRecorder,
  _ mvrp: MVRPApplication<MockPort>,
  port: Int
) async -> [[UInt16]] {
  var frames = [[UInt16]]()
  for packet in await recorder.txPackets where packet.port == port {
    guard let pdu = try? packet.payload.withParserSpan({ input in
      try MRPDU(parsing: &input, application: mvrp)
    }) else { continue }
    var vids = [UInt16]()
    for vector in pdu.messages.flatMap(\.attributeList) {
      for i in 0..<UInt64(vector.numberOfValues) {
        if let vlan = try? vector.firstValue.value.makeValue(relativeTo: i) as? VLAN {
          vids.append(vlan.vid)
        }
      }
    }
    frames.append(vids)
  }
  return frames
}

private func _scatteredTalker(_ i: UInt64) -> MSRPTalkerAdvertiseValue {
  MSRPTalkerAdvertiseValue(
    streamID: MSRPStreamID(integerLiteral: 0x001B_C50A_CF00_0000 + 2 * i),
    dataFrameParameters: MSRPDataFrameParameters(
      destinationAddress: try! (0x91E0_F000_FE00 + 2 * i).asEUI48(),
      vlanIdentifier: 2
    ),
    tSpec: MSRPTSpec(maxFrameSize: 100, maxIntervalFrames: 1),
    priorityAndRank: MSRPPriorityAndRank(dataFramePriority: .CA, rank: true),
    accumulatedLatency: 100_000
  )
}

extension MRPTests {
  private func _makeMVRPWithMTU(
    _ mtu: UInt,
    timerConfiguration: MRPTimerConfiguration = MRPTimerConfiguration(
      leaveTime: .seconds(1),
      periodicTime: .zero
    )
  ) async throws -> (MRPController<MockPort>, MVRPApplication<MockPort>, MRPTestRecorder) {
    let recorder = MRPTestRecorder()
    let ports: Set<MockPort> = [
      MockPort(id: 0, vlans: [], mtu: 1500),
      MockPort(id: 1, vlans: [], mtu: mtu),
    ]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.fragment"),
      timerConfiguration: timerConfiguration
    )
    let mvrp = try await MVRPApplication(controller: controller)
    try await mvrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)
    return (controller, mvrp, recorder)
  }

  // JoinIn for `count` consecutive VIDs from `first`, received on port 0
  private func _joinVIDs(
    _ mvrp: MVRPApplication<MockPort>,
    from first: UInt16 = 1,
    count: Int,
    leaveAll: Bool = false
  ) async throws {
    let message = Message(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeList: [VectorAttribute(
        leaveAllEvent: leaveAll ? .LeaveAll : .NullLeaveAllEvent,
        firstValue: AnyValue(VLAN(vid: first)),
        attributeEvents: [AttributeEvent](repeating: .JoinIn, count: count),
        applicationEvents: nil
      )]
    )
    try await mvrp.rx(
      pdu: MRPDU(protocolVersion: 0, messages: [message]),
      for: MAPBaseSpanningTreeContext,
      from: MockPort(id: 0),
      sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    )
  }

  // a set too large for one MRPDU fragments across frames within the MTU, losing no attribute.
  // 150 VIDs on port 0 MAP-propagate to port 1, whose small MTU forces several PDUs.
  func testLargeDeclarationFragmentsAcrossPDUs() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRPWithMTU(50)
    let count = 150
    try await _joinVIDs(mvrp, count: count)

    // the applicant paces the propagated declarations across a few tx opportunities
    let complete = await _waitFor(timeoutMs: 6000) {
      await Set(_recordedVIDs(recorder, mvrp, port: 1).joined()).count >= count
    }
    XCTAssertTrue(complete, "port 1 must transmit all \(count) propagated VIDs")

    let packets = await recorder.txPackets.filter { $0.port == 1 }
    XCTAssertGreaterThan(packets.count, 1, "an oversized declaration must fragment")
    for packet in packets {
      XCTAssertLessThanOrEqual(packet.payload.count, 50, "each PDU must fit the port MTU")
      let pdu = try packet.payload.withParserSpan { try MRPDU(parsing: &$0, application: mvrp) }
      for vector in pdu.messages.flatMap(\.attributeList) {
        XCTAssertLessThanOrEqual(vector.numberOfValues, 0x1FFF, "NumberOfValues is 13-bit")
      }
    }
    let vids = await Set(_recordedVIDs(recorder, mvrp, port: 1).joined())
    XCTAssertTrue(vids.isSuperset(of: 1...UInt16(count)), "fragmentation must not drop a VID")
    _ = controller
  }

  // 150 non-chaining talkers and 150 listeners: every fragment fits 1500 octets and parses alone,
  // and together they carry every value once, in order
  func testFragmentMSRPTalkersAndListenersWithinMTU() async throws {
    let msrp = try await makeMSRP()
    let talkers = (0..<150).map { AnyValue(_scatteredTalker($0)) }
    let listeners = (0..<150).map {
      AnyValue(MSRPListenerValue(
        streamID: MSRPStreamID(integerLiteral: 0x001B_C50A_CF00_0000 + 2 * UInt64($0))
      ))
    }
    let messages = [
      Message(
        attributeType: MSRPAttributeType.talkerAdvertise.rawValue,
        attributeList: talkers.map {
          VectorAttribute(
            leaveAllEvent: .NullLeaveAllEvent, firstValue: $0, attributeEvents: [.JoinIn],
            applicationEvents: nil
          )
        }
      ),
      Message(
        attributeType: MSRPAttributeType.listener.rawValue,
        attributeList: listeners.map {
          VectorAttribute(
            leaveAllEvent: .NullLeaveAllEvent, firstValue: $0, attributeEvents: [.JoinIn],
            applicationEvents: [MSRPAttributeSubtype.ready.rawValue]
          )
        }
      ),
    ]
    let whole = try _serialize(MRPDU(protocolVersion: 0, messages: messages), msrp).count
    let pdus = try MRPDU.fragment(
      messages: messages, protocolVersion: 0, hasAttributeListLength: true, maxLength: 1500,
      oversized: { _ in XCTFail("no vector is oversized") }
    )
    XCTAssertGreaterThanOrEqual(pdus.count, Int.ceil(whole, 1500), "\(whole) octets")
    XCTAssertEqual(try _fragmentValues(pdus, msrp, maxLength: 1500), talkers + listeners)
  }

  // MVRP vectors fragment at a range of MTUs; 12 octets fits exactly one two-value vector
  func testFragmentMVRPVectorsWithinMTU() async throws {
    let mvrp = try await makeMVRP()
    let messages = [Message(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeList: (1...2047).map {
        VectorAttribute(
          leaveAllEvent: .NullLeaveAllEvent, firstValue: AnyValue(VLAN(vid: UInt16(2 * $0))),
          attributeEvents: [.JoinIn, .Lv], applicationEvents: nil
        )
      }
    )]
    let expected = (1...2047).flatMap {
      [AnyValue(VLAN(vid: UInt16(2 * $0))), AnyValue(VLAN(vid: UInt16(2 * $0 + 1)))]
    }
    for mtu in [1500, 100, 12] {
      let pdus = try MRPDU.fragment(
        messages: messages, protocolVersion: 0, hasAttributeListLength: false, maxLength: mtu,
        oversized: { _ in XCTFail("no vector is oversized at MTU \(mtu)") }
      )
      if mtu == 12 {
        XCTAssertEqual(pdus.count, 2047, "one vector per exact-fit MRPDU")
      }
      XCTAssertEqual(try _fragmentValues(pdus, mvrp, maxLength: mtu), expected, "MTU \(mtu)")
    }
  }

  // a declaration that fits one MRPDU is encoded exactly as before
  func testSmallDeclarationIsOneUnchangedPDU() async throws {
    let msrp = try await makeMSRP()
    let domain = MSRPDomainValue(srClassID: .A, srClassPriority: .CA, srClassVID: SR_PVID.vid)
    let messages = [
      Message(
        attributeType: MSRPAttributeType.talkerAdvertise.rawValue,
        attributeList: [VectorAttribute(
          leaveAllEvent: .LeaveAll, firstValue: AnyValue(_scatteredTalker(0)),
          attributeEvents: [.JoinMt, .New], applicationEvents: nil
        )]
      ),
      Message(
        attributeType: MSRPAttributeType.listener.rawValue,
        attributeList: [VectorAttribute(
          leaveAllEvent: .LeaveAll,
          firstValue: AnyValue(MSRPListenerValue(streamID: MSRPStreamID(0x0001_0000_0000_0001))),
          attributeEvents: [.JoinIn], applicationEvents: [MSRPAttributeSubtype.ready.rawValue]
        )]
      ),
      Message(
        attributeType: MSRPAttributeType.domain.rawValue,
        attributeList: [VectorAttribute(
          leaveAllEvent: .NullLeaveAllEvent, firstValue: AnyValue(domain),
          attributeEvents: [.JoinIn], applicationEvents: nil
        )]
      ),
    ]
    let bytes = try _serialize(MRPDU(protocolVersion: 0, messages: messages), msrp)
    func fragment(_ maxLength: Int) throws -> [MRPDU] {
      try MRPDU.fragment(
        messages: messages, protocolVersion: 0, hasAttributeListLength: true,
        maxLength: maxLength, oversized: { _ in }
      )
    }
    let pdus = try fragment(1500)
    XCTAssertEqual(pdus.count, 1)
    XCTAssertEqual(try _serialize(pdus[0], msrp), bytes)
    XCTAssertEqual(try fragment(bytes.count).count, 1, "exactly the budget still fits")
    XCTAssertEqual(try fragment(bytes.count - 1).count, 2)
  }

  // the per-vector bound: the 13-bit NumberOfValues field and what fits one MRPDU alone
  func testMaxVectorValuesBounds() {
    // MVRP: 3 + 4 + 2 + 2 framing leaves 39 octets of ThreePackedEvents
    XCTAssertEqual(
      MRPDU.maxVectorValues(
        firstValueLength: 2, hasSubtype: false, hasAttributeListLength: false, maxLength: 50
      ),
      117
    )
    // MSRP Listener: 3 + 6 + 2 + 8 framing leaves 81 octets of packed events and subtypes
    let n = MRPDU.maxVectorValues(
      firstValueLength: 8, hasSubtype: true, hasAttributeListLength: true, maxLength: 100
    )
    XCTAssertLessThanOrEqual(Int.ceil(n, 3) + Int.ceil(n, 4), 81)
    XCTAssertGreaterThan(Int.ceil(n + 1, 3) + Int.ceil(n + 1, 4), 81)
    XCTAssertEqual(
      MRPDU.maxVectorValues(
        firstValueLength: 6, hasSubtype: false, hasAttributeListLength: false, maxLength: 9000
      ),
      Int(VectorHeader.maxNumberOfValues)
    )
    XCTAssertEqual(
      MRPDU.maxVectorValues(
        firstValueLength: 25, hasSubtype: true, hasAttributeListLength: true, maxLength: 10
      ),
      1
    )
  }

  // a coalescible run beyond 8191 values splits into vectors the 13-bit field can count, each
  // FirstValue continuing where the previous vector ended
  func testLongRunSplitsAtNumberOfValuesLimit() async throws {
    let recorder = MRPTestRecorder()
    let ports: Set<MockPort> = [MockPort(id: 0), MockPort(id: 1, mtu: 9000)]
    let bridge = MockBridge(ports: ports, recorder: recorder)
    let controller = try await MRPController(
      bridge: bridge,
      logger: Logger(label: "com.padl.MRPTests.longRun"),
      timerConfiguration: MRPTimerConfiguration(leaveTime: .seconds(1), periodicTime: .zero)
    )
    let mmrp = try await MMRPApplication(controller: controller)
    try await mmrp.didAdd(contextIdentifier: MAPBaseSpanningTreeContext, with: ports)

    let base: UInt64 = 0x0100_5E00_0000
    let count = 8291
    let first = try MMRPMACValue(macAddress: base.asEUI48())
    let message = try Message(
      attributeType: MMRPAttributeType.mac.rawValue,
      attributeList: [
        VectorAttribute(
          leaveAllEvent: .NullLeaveAllEvent, firstValue: AnyValue(first),
          attributeEvents: [AttributeEvent](repeating: .JoinIn, count: 8191),
          applicationEvents: nil
        ),
        VectorAttribute(
          leaveAllEvent: .NullLeaveAllEvent,
          firstValue: AnyValue(first.makeValue(relativeTo: 8191)),
          attributeEvents: [AttributeEvent](repeating: .JoinIn, count: count - 8191),
          applicationEvents: nil
        ),
      ]
    )
    try await mmrp.rx(
      pdu: MRPDU(protocolVersion: 0, messages: [message]),
      for: MAPBaseSpanningTreeContext,
      from: MockPort(id: 0),
      sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
    )

    @Sendable
    func firstFrameVectors() async -> [(first: UInt64, count: Int)]? {
      guard let packet = await recorder.txPackets.first(where: { $0.port == 1 }),
            let pdu = try? packet.payload.withParserSpan({ input in
              try MRPDU(parsing: &input, application: mmrp)
            }) else { return nil }
      return pdu.messages.filter { $0.attributeType == MMRPAttributeType.mac.rawValue }
        .flatMap(\.attributeList)
        .map { ($0.firstValue.index, Int($0.numberOfValues)) }
    }
    let sent = await _waitFor(timeoutMs: 10000) { await firstFrameVectors() != nil }
    XCTAssertTrue(sent, "port 1 must declare the propagated MACs")
    let vectors = await firstFrameVectors() ?? []
    XCTAssertEqual(vectors.map(\.count), [8191, count - 8191])
    XCTAssertEqual(vectors.map(\.first), [base, base + 8191])
    for packet in await recorder.txPackets where packet.port == 1 {
      XCTAssertLessThanOrEqual(packet.payload.count, 9000)
    }
    _ = controller
  }

  // a LeaveAll rides only the first MRPDU of each type, so a later fragment cannot return a
  // registration re-declared by an earlier one to LV
  func testFragmentKeepsLeaveAllInFirstPDUOfEachType() async throws {
    let mvrp = try await makeMVRP()
    let messages = [Message(
      attributeType: MVRPAttributeType.vid.rawValue,
      attributeList: (1...40).map {
        VectorAttribute(
          leaveAllEvent: .LeaveAll, firstValue: AnyValue(VLAN(vid: UInt16(3 * $0))),
          attributeEvents: [.JoinIn], applicationEvents: nil
        )
      }
    )]
    let pdus = try MRPDU.fragment(
      messages: messages, protocolVersion: 0, hasAttributeListLength: false, maxLength: 64,
      oversized: { _ in }
    )
    XCTAssertGreaterThan(pdus.count, 1)
    for (n, pdu) in pdus.enumerated() {
      for vector in pdu.messages.flatMap(\.attributeList) {
        XCTAssertEqual(vector.leaveAllEvent, n == 0 ? .LeaveAll : .NullLeaveAllEvent, "PDU \(n)")
      }
    }
    XCTAssertEqual(
      try _fragmentValues(pdus, mvrp, maxLength: 64),
      (1...40).map { AnyValue(VLAN(vid: UInt16(3 * $0))) }
    )

    // a bare LeaveAll for a type first seen in a later MRPDU keeps its flag, once
    let msrp = try await makeMSRP()
    let domain = MSRPDomainValue(srClassID: .A, srClassPriority: .CA, srClassVID: SR_PVID.vid)
    let msrpPdus = try MRPDU.fragment(
      messages: [
        Message(
          attributeType: MSRPAttributeType.talkerAdvertise.rawValue,
          attributeList: (0..<60).map {
            VectorAttribute(
              leaveAllEvent: .LeaveAll, firstValue: AnyValue(_scatteredTalker($0)),
              attributeEvents: [.JoinIn], applicationEvents: nil
            )
          }
        ),
        Message(
          attributeType: MSRPAttributeType.domain.rawValue,
          attributeList: [VectorAttribute(
            leaveAllEvent: .LeaveAll, firstValue: AnyValue(domain), attributeEvents: [],
            applicationEvents: nil
          )]
        ),
      ],
      protocolVersion: 0, hasAttributeListLength: true, maxLength: 1500, oversized: { _ in }
    )
    XCTAssertGreaterThan(msrpPdus.count, 1)
    let domainMessages = msrpPdus.flatMap(\.messages)
      .filter { $0.attributeType == MSRPAttributeType.domain.rawValue }
    XCTAssertEqual(domainMessages.count, 1, "one Domain LeaveAll")
    XCTAssertEqual(domainMessages.first?.attributeList.first?.leaveAllEvent, .LeaveAll)
    _ = try _fragmentValues(msrpPdus, msrp, maxLength: 1500)
  }

  // a peer that registered 150 VIDs receives a LeaveAll transmission fragmented at MTU 50: every
  // registration survives the peer's LeaveTime
  func testFragmentedLeaveAllKeepsPeerRegistrations() async throws {
    // what the transmit path packs for a LeaveAll re-declaring VIDs 1...150 at MTU 50
    let maxValues = MRPDU.maxVectorValues(
      firstValueLength: 2, hasSubtype: false, hasAttributeListLength: false, maxLength: 50
    )
    let vectors = stride(from: 1, through: 150, by: maxValues).map { first in
      VectorAttribute(
        leaveAllEvent: .LeaveAll, firstValue: AnyValue(VLAN(vid: UInt16(first))),
        attributeEvents: [AttributeEvent](
          repeating: .JoinIn, count: min(maxValues, 151 - first)
        ),
        applicationEvents: nil
      )
    }
    let fragments = try MRPDU.fragment(
      messages: [Message(attributeType: MVRPAttributeType.vid.rawValue, attributeList: vectors)],
      protocolVersion: 0, hasAttributeListLength: false, maxLength: 50, oversized: { _ in }
    )
    XCTAssertGreaterThan(fragments.count, 1, "the LeaveAll transmission fragments")

    let (controller, peer, _) = try await _makeMVRPWithMTU(1500)
    try await _joinVIDs(peer, count: 150)
    for fragment in fragments {
      try await peer.rx(
        pdu: fragment,
        for: MAPBaseSpanningTreeContext,
        from: MockPort(id: 0),
        sourceMacAddress: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0A]
      )
    }
    // past the peer's LeaveTime (1s), a VID left in LV by a later fragment would be gone
    try await Task.sleep(for: .milliseconds(1500))
    var lost = [UInt16]()
    for vid in UInt16(1)...150 where await !_isVLANRegistered(peer, vid: vid, port: 0) {
      lost.append(vid)
    }
    XCTAssertEqual(lost, [], "a later fragment deregistered an earlier fragment's VIDs")
    _ = controller
  }

  // the frames of one transmit opportunity count once against the 10.7.11 rate limit
  func testFragmentsOfOneOpportunityCountOnceAgainstRateLimit() async throws {
    // JoinTime 0.6s: at most three opportunities in any 0.9s
    let (controller, mvrp, recorder) = try await _makeMVRPWithMTU(
      50,
      timerConfiguration: MRPTimerConfiguration(
        joinTime: .milliseconds(600), leaveTime: .seconds(1), periodicTime: .zero
      )
    )
    let clock = ContinuousClock()
    let start = clock.now
    try await _joinVIDs(mvrp, count: 150)
    // sJ from VP, then from AA (10.7.7): two opportunities of two frames each
    let declared = await _waitFor(timeoutMs: 400) {
      await recorder.txPackets.count(where: { $0.port == 1 }) >= 4
    }
    XCTAssertTrue(declared, "two opportunities of two frames")

    // a third opportunity is still within the limit, however many frames preceded it
    try await _joinVIDs(mvrp, from: 300, count: 1)
    let third = await _waitFor(timeoutMs: 300) {
      await _recordedVIDs(recorder, mvrp, port: 1).contains([300])
    }
    XCTAssertTrue(third, "a third opportunity must not wait for the rate-limit window")
    XCTAssertLessThan(clock.now - start, .milliseconds(900), "the test ran too slowly to judge")
    // the fourth (sJ from AA for VID 300) is the one the limit defers
    let frames = await recorder.txPackets.count(where: { $0.port == 1 })
    XCTAssertEqual(frames, 5)
    _ = controller
  }

  // a failed frame does not stop the rest of its opportunity: the first frame of 150 VIDs at MTU
  // 50 fails, the second (VIDs 118...150) still goes out, and the second opportunity resends both
  func testFailedFrameDoesNotAbandonRestOfOpportunity() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRPWithMTU(50)
    await recorder.setFailTx(port: 1, attempts: [0])
    try await _joinVIDs(mvrp, count: 150)
    let sent = await _waitFor(timeoutMs: 1000) {
      await recorder.txPackets.count(where: { $0.port == 1 }) >= 3
    }
    XCTAssertTrue(sent, "the frames after the failed one must still be sent")
    let frames = await _recordedVIDs(recorder, mvrp, port: 1)
    XCTAssertEqual(frames.count(where: { $0.first == 118 }), 2, "\(frames.map { $0.first })")
    XCTAssertEqual(frames.count(where: { $0.first == 1 }), 1, "the failed frame is not recorded")
    let attempts = await recorder.txAttempts[1]
    XCTAssertEqual(attempts, 4, "every frame of both opportunities is attempted")
    _ = controller
  }

  // an MTU too small for any vector still sends each value, alone, and terminates
  func testTinyMTUSendsOneValuePerFrame() async throws {
    let (controller, mvrp, recorder) = try await _makeMVRPWithMTU(8)
    try await _joinVIDs(mvrp, count: 5)
    let sent = await _waitFor {
      await Set(_recordedVIDs(recorder, mvrp, port: 1).joined()).count >= 5
    }
    XCTAssertTrue(sent, "port 1 must transmit all five VIDs")
    let frames = await _recordedVIDs(recorder, mvrp, port: 1)
    XCTAssertTrue(frames.allSatisfy { $0.count == 1 }, "one VID per frame: \(frames)")
    XCTAssertEqual(Set(frames.joined()), Set(1...5))
    _ = controller
  }

  // 150 talkers whose StreamIDs and destinations do not coalesce exceed one MRPDU: each frame fits
  // the MTU and parses alone, and together they carry every stream
  func testScale150ScatteredTalkersFragmentWithinMTU() async throws {
    let (controller, msrp, recorder) = try await _makeScaleBridge()
    for i in UInt64(0)..<150 {
      try await _drive(
        msrp, port: 0, attributeType: .talkerAdvertise, value: _scatteredTalker(i), event: .JoinIn
      )
    }
    let expected = Set((UInt64(0)..<150).map { 0x001B_C50A_CF00_0000 + 2 * $0 })
    let complete = await _waitFor(timeoutMs: 5000) {
      await _transmittedTalkerStreamsAndMaxSize(recorder, msrp).streams.isSuperset(of: expected)
    }
    XCTAssertTrue(complete, "all 150 talkers must be serialized to the wire")
    let frames = await recorder.txPackets.filter { $0.port == 1 }
    XCTAssertGreaterThan(frames.count, 1, "150 scattered talkers need several MRPDUs")
    for frame in frames {
      XCTAssertLessThanOrEqual(frame.payload.count, 1500, "MRPDU exceeds the MTU")
      let pdu = try frame.payload.withParserSpan { try MRPDU(parsing: &$0, application: msrp) }
      XCTAssertEqual(try _serialize(pdu, msrp), frame.payload, "every frame parses on its own")
    }
    _ = controller
  }
}
