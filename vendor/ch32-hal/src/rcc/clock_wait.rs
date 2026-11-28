//! Bounded clock polls: a step that does not complete is named and recorded.

/// The clock step that failed, also used as the retained fault code.
#[derive(Debug,Copy,Clone,PartialEq,Eq)]
#[repr(u32)]
pub enum Fault {
    /// The internal oscillator did not become ready.
    HsiNotReady=1,
    /// SYSCLK did not return to the internal oscillator.
    HsiNotSelected=2,
    /// The inherited PLL did not stop within its budget.
    PllDidNotStop=3,
    /// The external oscillator did not become ready.
    HseNotReady=4,
    /// The requested PLL did not lock.
    PllNotReady=5,
    /// SYSCLK did not select the requested source.
    SysclkNotSelected=6,
}
impl Fault {
    /// Poll counts, independent of a timebase that is not initialized yet.
    pub const fn limit(self)->usize {match self {Self::HseNotReady=>200_000,_=>50_000}}
    /// Reset only when the safe HSI clock cannot be established.
    pub const fn reset_required(self)->bool {matches!(self,Self::HsiNotReady|Self::HsiNotSelected)}
    /// Decode a recorded fault code.
    pub const fn from_code(code:u32)->Option<Self> {
        match code {1=>Some(Self::HsiNotReady),2=>Some(Self::HsiNotSelected),3=>Some(Self::PllDidNotStop),
            4=>Some(Self::HseNotReady),5=>Some(Self::PllNotReady),6=>Some(Self::SysclkNotSelected),_=>None}
    }
    /// The failed step's name in fault reports.
    pub const fn name(self)->&'static str {match self {
        Self::HsiNotReady=>"clock-hsi-ready",Self::HsiNotSelected=>"clock-hsi-select",
        Self::PllDidNotStop=>"clock-pll-stop",Self::HseNotReady=>"clock-hse-ready",
        Self::PllNotReady=>"clock-pll-lock",Self::SysclkNotSelected=>"clock-sysclk-select",
    }}
}
use core::sync::atomic::{AtomicU32,Ordering::Relaxed};
// Written only during clock startup; reports read them after USB is running.
static DIAGNOSTICS:[AtomicU32;3]=[const {AtomicU32::new(0)};3];
/// Failed HSE and PLL polls, and the code of the failed step (0 if none).
pub fn diagnostics()->[u32;3] {DIAGNOSTICS.each_ref().map(|v|v.load(Relaxed))}
/// Stop at the first ready sample, or return the named step after its budget.
pub fn wait(fault:Fault,mut ready:impl FnMut()->bool)->Result<(),Fault> {
    let mut failed=0;
    let result=loop {
        if ready() {break Ok(());}
        failed+=1;
        if failed==fault.limit() {break Err(fault);}
    };
    if fault==Fault::HseNotReady {DIAGNOSTICS[2].store(0,Relaxed);}
    let index=match fault {Fault::HseNotReady=>Some(0),Fault::PllNotReady=>Some(1),_=>None};
    if let Some(index)=index {DIAGNOSTICS[index].store(failed as u32,Relaxed);}
    if result.is_err() {DIAGNOSTICS[2].store(fault as u32,Relaxed);}
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn each_clock_wait_is_bounded_and_accepts_the_last_allowed_sample() {
        for code in 1..=6 {
            let fault=Fault::from_code(code).unwrap();let mut samples=0;
            assert_eq!(wait(fault,||{samples+=1;false}),Err(fault));
            assert_eq!(samples,if code==4 {200_000}else{50_000});
            samples=0;assert_eq!(wait(fault,||{samples+=1;samples==fault.limit()}),Ok(()));
            samples=0;assert_eq!(wait(fault,||{samples+=1;true}),Ok(()));assert_eq!(samples,1);
            assert_eq!(fault.reset_required(),code<=2);
        }
    }
}
