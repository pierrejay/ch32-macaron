use crate::{ncn_init::{self,Port},plca,settings::format};
use std::collections::BTreeMap;
#[derive(Default)]
struct Ncn {registers:BTreeMap<(u8,u16),u32>,writes:Vec<(u8,u16,u32)>,now:u64,reset:bool}
impl Port for Ncn {
    type Error=();
    fn read(&mut self,map:u8,reg:u16)->Result<u32,()> {
        Ok(match (map,reg) {(0,1)=>0xbc0189a1,(0,8)=>0x40,_=>*self.registers.get(&(map,reg)).unwrap_or(&0)})
    }
    fn write(&mut self,map:u8,reg:u16,value:u32)->Result<(),()> {
        self.registers.insert((map,reg),value);self.writes.push((map,reg,value));Ok(())
    }
    fn transient_reply(_: &())->bool {false}
    async fn delay(&mut self,ms:u64) {self.now+=ms;}
    fn now_ms(&self)->u64 {self.now}
    fn reset(&mut self,on:bool) {self.reset=on;}
    fn reset_low(&self)->bool {self.reset}
}
#[test]
fn boot_applies_loaded_2cfg_plca_before_sync_and_rejects_invalid_intent() {
    for (bytes,accepted,c0,c1) in [([1,0,3,24,0,128],true,0x8000,0x0300),
        ([1,255,0,0,1,0],false,0,0x08ff)] {
        let config=format::Config::DEFAULT.with_plca(bytes);
        let mut page=[0;256];format::encode(format::Image {generation:1,config},&mut page);
        let (_,image)=format::decode(&page);
        let control=plca::Control::new();
        assert_eq!(control.load(plca::Config::from_bytes(image.unwrap().config.plca())),accepted);
        let mut ncn=Ncn::default();
        let words=control.desired_words();
        use core::task::{Context,Poll,Waker};
        {
            let mut boot=std::pin::pin!(ncn_init::initialize_with(&mut ncn,&words));
            assert!(matches!(boot.as_mut().poll(&mut Context::from_waker(Waker::noop())),Poll::Ready(Ok(_))));
        }
        assert_eq!(ncn.registers[&(4,0xca01)],c0);
        assert_eq!(ncn.registers[&(4,0xca02)],c1);
        assert_eq!(ncn.writes.last(),Some(&(0,4,0x8c06)));
    }
}
