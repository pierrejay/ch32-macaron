//! Register response decision shared by every non-control OUT arm path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Response { Ack, Nyet, Nak, Stall }
pub(crate) fn response(selected: u32, index: usize, high_speed: bool, enabled: bool, stalled: bool) -> Response {
    if stalled { Response::Stall }
    else if !enabled { Response::Nak }
    else if index>0 && index<16 && high_speed && selected & (1<<index)!=0 { Response::Nyet }
    else { Response::Ack }
}
pub(crate) fn configurable(index: usize, bulk: bool, mps: u16, enabled: bool) -> bool {
    index>0 && index<16 && bulk && mps==512 && !enabled
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn allocated_ncm_out_three_is_selected_without_touching_other_endpoints() {
        for index in 0..16 {
            assert_eq!(response(1<<3,index,true,true,false),if index==3 {Response::Nyet}else{Response::Ack});
        }
    }
    #[test]
    fn scope_tracks_metadata_even_when_endpoint_numbers_change() {
        for selected in 1..16 { for index in 0..16 {
            assert_eq!(response(1<<selected,index,true,true,false)==Response::Nyet,index==selected);
        }}
    }
    #[test]
    fn opt_in_rejects_ep0_nonbulk_other_sizes_and_enabled_handles() {
        for mps in 0..=1024 {
            assert_eq!(configurable(3,true,mps,false),mps==512);
        }
        for index in [0,16,255] { assert!(!configurable(index,true,512,false)); }
        assert!(!configurable(3,false,512,false));
        assert!(!configurable(3,true,512,true));
    }
    #[test]
    fn disabled_stalled_full_speed_and_unselected_never_arm_nyet() {
        for index in 0..16 {
            assert_eq!(response(u32::MAX,index,false,true,false),Response::Ack);
            assert_eq!(response(u32::MAX,index,true,false,false),Response::Nak);
            assert_eq!(response(u32::MAX,index,true,true,true),Response::Stall);
            assert_eq!(response(0,index,true,true,false),Response::Ack);
        }
    }
}
