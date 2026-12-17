// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

// The compact forms MSRP logs values in.

mod common;

use common::{TalkerSpec, advertise_with};
use mrp::Pcp;
use mrp::msrp::{
    MsrpDeclarationType, MsrpDomain, MsrpFailure, MsrpSystemId, MsrpValue, SrClassId,
    TsnFailureCode,
};

#[test]
fn test_values_display_compactly() {
    let value = advertise_with(0x0001_0000_0000_0005, TalkerSpec::default());
    assert_eq!(
        value.to_string(),
        "Advertise 0x0001000000000005 to 91:e0:f0:00:00:01 vlan 2 priority 3 rank emergency \
         tspec 64x1 latency 1000"
    );
    let MsrpValue::TalkerAdvertise(talker) = value else {
        unreachable!()
    };
    let failure = MsrpFailure {
        system_id: MsrpSystemId(0x8000_0000_0000_0001),
        failure_code: TsnFailureCode::InsufficientBandwidth,
    };
    assert!(
        MsrpValue::TalkerFailed(talker, failure)
            .to_string()
            .ends_with("code 1 (insufficient bandwidth) from 8000000000000001")
    );
    let domain = MsrpDomain {
        sr_class_id: SrClassId::A,
        sr_class_priority: Pcp::Ca,
        sr_class_vid: 2,
    };
    assert_eq!(
        MsrpValue::Domain(domain).to_string(),
        "Domain class A priority 3 vlan 2"
    );
    assert_eq!(
        MsrpDeclarationType::ListenerAskingFailed.to_string(),
        "AskingFailed"
    );
}
