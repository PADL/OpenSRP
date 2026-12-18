//
// Copyright (c) 2024 PADL Software Pty Ltd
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

enum MVRPAttributeType: AttributeType, CaseIterable {
  case vid = 1

  static var validAttributeTypes: ClosedRange<AttributeType> {
    allCases.first!.rawValue...allCases.last!.rawValue
  }
}

public typealias MVRPVIDValue = VLAN

/// The highest VID an MVRP FirstValue may carry (IEEE 802.1Q-2022 11.2.3.1.7).
public let MVRPMaxVID: UInt16 = 4094

extension VLAN: Value {
  public func serialize(into serializationContext: inout SerializationContext) throws {
    serializationContext.serialize(uint16: vid)
  }

  public init(parsing input: inout ParserSpan) throws {
    let newVid = try UInt16(parsing: &input, storedAsBigEndian: UInt16.self)
    guard newVid <= MVRPMaxVID else { throw MRPError.invalidAttributeValue }
    self.init(vid: newVid)
  }

  public var index: UInt64 {
    UInt64(vid)
  }

  public init() {
    self.init(vid: 0)
  }

  public func isEqualIdentity(to other: any Value) -> Bool { other.index == index }

  public func makeValue(relativeTo index: UInt64) throws -> Self {
    let newVid = UInt64(vid) + index
    guard newVid <= UInt64(MVRPMaxVID) else { throw MRPError.invalidAttributeValue }
    return Self(vid: UInt16(newVid))
  }
}
