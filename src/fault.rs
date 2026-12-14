//! Injected faults for the visual verifier's self-test (`planor-rec verify --inject <kind>`).
//!
//! Every check of the verifier must catch a real fault in Planor's own output, not only synthetic images. The
//! verifier starts its isolated Planor with `PLANOR_FAULT=<kind>`; outside test mode (`PLANOR_TEST_MODE` /
//! `PLANOR_INSTANCE`) the variable is ignored, so a user's daemon can never be broken by it.
//!
//! Kinds:
//! - `offset`: every placement lands 1 px right of the plan (frame record and EXPECT still carry the plan).
//! - `proxy_offset`: stand-in pictures are drawn 3 px right of where the frame record says.
//! - `stall`: every 30th render frame sleeps 40 ms before drawing.
//! - `drop_handoff`: scroll landings drop their stand-ins in the frame of the placement (the #121 bug).
//! - `no_holes`: the overlay never cuts holes (privileged windows get painted over).
//! - `no_park_wait`: a keyboard scroll opens its gaps before the parked windows left the screen (the #123 bug).
//! - `async_place_jitter`: async placement waits a stable 20–50 ms before dispatch; stale epochs are discarded.
//! - `wrong_border`: borders are painted red instead of the planned colour (the #124 border check).

use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    None,
    Offset,
    ProxyOffset,
    Stall,
    DropHandoff,
    NoHoles,
    NoParkWait,
    AsyncPlaceJitter,
    WrongBorder,
}

pub fn parse(v: &str) -> Fault {
    match v {
        "offset" => Fault::Offset,
        "proxy_offset" => Fault::ProxyOffset,
        "stall" => Fault::Stall,
        "drop_handoff" => Fault::DropHandoff,
        "no_holes" => Fault::NoHoles,
        "no_park_wait" => Fault::NoParkWait,
        "async_place_jitter" => Fault::AsyncPlaceJitter,
        "wrong_border" => Fault::WrongBorder,
        _ => Fault::None,
    }
}

pub fn active() -> Fault {
    static F: OnceLock<Fault> = OnceLock::new();
    *F.get_or_init(|| {
        if !crate::test_mode() {
            return Fault::None;
        }
        let f = parse(&std::env::var("PLANOR_FAULT").unwrap_or_default());
        if f != Fault::None {
            crate::diag::trace(format!("FAULT injected: {f:?}"));
        }
        f
    })
}

pub fn is(f: Fault) -> bool {
    active() == f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_parse_and_unknown_is_none() {
        assert_eq!(parse("offset"), Fault::Offset);
        assert_eq!(parse("proxy_offset"), Fault::ProxyOffset);
        assert_eq!(parse("stall"), Fault::Stall);
        assert_eq!(parse("drop_handoff"), Fault::DropHandoff);
        assert_eq!(parse("no_holes"), Fault::NoHoles);
        assert_eq!(parse("no_park_wait"), Fault::NoParkWait);
        assert_eq!(parse("async_place_jitter"), Fault::AsyncPlaceJitter);
        assert_eq!(parse("wrong_border"), Fault::WrongBorder);
        assert_eq!(parse(""), Fault::None);
        assert_eq!(parse("rm -rf"), Fault::None);
    }
}
