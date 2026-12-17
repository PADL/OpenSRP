// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2024-2026 PADL Software Pty Ltd

use std::fmt;

use crate::base::event::{ProtocolEvent, StateMachineHandlerFlags};

use super::registrar::RegistrarState;

/// Applicant state (Table 10-3); `Vo` is the Begin! state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ApplicantState {
    /// Very anxious Observer
    #[default]
    Vo,
    /// Very anxious Passive
    Vp,
    /// Very anxious New
    Vn,
    /// Anxious New
    An,
    /// Anxious Active
    Aa,
    /// Quiet Active
    Qa,
    /// Leaving Active
    La,
    /// Anxious Observer
    Ao,
    /// Quiet Observer
    Qo,
    /// Anxious Passive
    Ap,
    /// Quiet Passive
    Qp,
    /// Leaving Observer
    Lo,
}

/// Applicant transmit actions (10.7.6.2-5); the `Optional` variants are the bracketed ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApplicantAction {
    /// send New
    SN,
    /// send JoinIn or JoinMt
    SJ,
    /// send Lv
    SL,
    /// send In or Mt
    S,
    /// [s]
    SOptional,
    /// [sJ]
    SJOptional,
}

impl ApplicantAction {
    #[must_use]
    pub fn is_encoding_optional(self) -> bool {
        matches!(self, Self::SJOptional | Self::SOptional)
    }
}

impl ApplicantState {
    #[must_use]
    pub fn is_declared(self) -> bool {
        matches!(
            self,
            Self::Vp | Self::Vn | Self::An | Self::Aa | Self::Qa | Self::La | Self::Ap | Self::Qp
        )
    }

    /// Table 10-3 transition. Returns the new state, the transmit action, and whether a transmit
    /// opportunity is requested (fn 6). A missing Registrar counts as MT.
    #[must_use]
    #[allow(
        clippy::too_many_lines,
        reason = "one exhaustive match mirrors Table 10-3 cell by cell"
    )]
    pub fn step(
        self,
        event: ProtocolEvent,
        registrar: Option<RegistrarState>,
        flags: StateMachineHandlerFlags,
    ) -> (Self, Option<ApplicantAction>, bool) {
        use ApplicantAction::{S, SJ, SJOptional, SL, SN, SOptional};
        use ApplicantState::{Aa, An, Ao, Ap, La, Lo, Qa, Qo, Qp, Vn, Vo, Vp};
        use ProtocolEvent as E;

        let registrar = registrar.unwrap_or(RegistrarState::Mt);
        let registered = registrar.is_registered();
        let p2p = flags.contains(StateMachineHandlerFlags::OPER_POINT_TO_POINT_MAC);
        let is_la = event == E::TxLa;

        let (state, action) = match event {
            E::Begin => (Vo, None),
            E::New => (if self == An { An } else { Vn }, None),
            E::Join => (
                match self {
                    Lo | Vo => Vp,
                    La => Aa,
                    Ao => Ap,
                    Qo => Qp,
                    s => s,
                },
                None,
            ),
            E::Lv => (
                match self {
                    Vp => Vo,
                    Vn | An | Aa | Qa => La,
                    Ap => Ao,
                    Qp => Qo,
                    s => s,
                },
                None,
            ),
            // fn 4: ignored on a point-to-point MAC
            E::RJoinIn => (
                match self {
                    Vo if !p2p => Ao,
                    Vp if !p2p => Ap,
                    Aa => Qa,
                    Ao => Qo,
                    Ap => Qp,
                    s => s,
                },
                None,
            ),
            // fn 5: ignored unless point-to-point
            E::RIn => (if self == Aa && p2p { Qa } else { self }, None),
            E::RJoinMt | E::RMt => (
                match self {
                    Qa => Aa,
                    Qo => Ao,
                    Qp => Ap,
                    Lo => Vo,
                    s => s,
                },
                None,
            ),
            E::RLv | E::RLvNow | E::RLa | E::ReDeclare => (
                match self {
                    An => Vn,
                    Aa | Qa | Ap | Qp => Vp,
                    // ProAV Bridge 8.3: rLA! leaves VO/AO/QO alone while the Registrar is MT
                    Vo | Ao | Qo if event == E::RLa && !registered => self,
                    // Table 10-3 fn 1 (Applicant-Only: VO, not LO); fn 12 New-Only is not modelled
                    Vo | Ao | Qo
                        if flags.contains(StateMachineHandlerFlags::APPLICANT_ONLY_PARTICIPANT) =>
                    {
                        Vo
                    }
                    Vo | Ao | Qo => Lo,
                    s => s,
                },
                None,
            ),
            E::Periodic => (
                match self {
                    Qa => Aa,
                    Qp => Ap,
                    s => s,
                },
                None,
            ),
            E::Tx | E::TxLa => match self {
                // ProAV Bridge 8.3: on txLA!, stay in VO/AO/QO (not LO) if the Registrar is MT
                Vo | Ao | Qo => (if is_la && registered { Lo } else { self }, Some(SOptional)),
                Vp => (Aa, Some(if is_la { S } else { SJ })),
                Vn => (An, Some(SN)),
                // fn 8: tx! goes to QA only if the Registrar is IN; txLA! always QA
                An => (
                    if is_la || registrar == RegistrarState::In {
                        Qa
                    } else {
                        Aa
                    },
                    Some(SN),
                ),
                Aa | Ap => (Qa, Some(SJ)),
                Qa => (Qa, Some(if is_la { SJ } else { SJOptional })),
                // LA/txLA! -> LO unconditionally, as for txLAF!
                La if is_la => (Lo, Some(SOptional)),
                La => (Vo, Some(SL)),
                Qp if is_la => (Qa, Some(SJ)),
                Qp => (Qp, Some(SOptional)),
                #[allow(clippy::match_same_arms, reason = "one Table 10-3 cell per arm")]
                Lo if is_la => (Lo, Some(SOptional)),
                Lo => (Vo, Some(S)),
            },
            E::TxLaf => (
                match self {
                    Vp | Aa | Qa | Ap | Qp => Vp,
                    Vn | An => Vn,
                    La => Lo,
                    // ProAV Bridge 8.3: on txLAF!, no transition to LO if the Registrar is MT
                    Vo | Ao | Qo if registered => Lo,
                    s => s,
                },
                None,
            ),
            E::RNew | E::Flush | E::LeaveTimer | E::LeaveAllTimer | E::PeriodicTimer => {
                (self, None)
            }
        };

        let tx_opportunity = state != self && matches!(state, Vn | An | Aa | La | Vp | Ap | Lo);
        (state, action, tx_opportunity)
    }

    /// Applies `step` in place.
    pub fn handle(
        &mut self,
        event: ProtocolEvent,
        registrar: Option<RegistrarState>,
        flags: StateMachineHandlerFlags,
    ) -> (Option<ApplicantAction>, bool) {
        let (state, action, tx_opportunity) = self.step(event, registrar, flags);
        *self = state;
        (action, tx_opportunity)
    }
}

impl fmt::Display for ApplicantState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Vo => "VO",
            Self::Vp => "VP",
            Self::Vn => "VN",
            Self::An => "AN",
            Self::Aa => "AA",
            Self::Qa => "QA",
            Self::La => "LA",
            Self::Ao => "AO",
            Self::Qo => "QO",
            Self::Ap => "AP",
            Self::Qp => "QP",
            Self::Lo => "LO",
        })
    }
}
