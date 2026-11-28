use crate::settings_format::{self as c,Config,Image,Load};
#[test]
fn switch_edit_preserves_every_other_config_byte() {
    let mut cfg=Config(core::array::from_fn(|i|i as u8));let before=cfg;
    cfg=cfg.with_switch([7,3,5],[0,1,1]);
    assert_eq!(cfg.switch(),([7,3,5],[0,1,1]));
    let edited=c::KIND_BY_PORT.map(|kind| kind*4);
    for i in 0..52 {
        if !edited.iter().any(|at| i==*at || i==at+1) {assert_eq!(cfg.0[i],before.0[i]);}
    }
    let mut page=[0;256];c::encode(Image {generation:5,config:cfg},&mut page);
    assert_eq!(c::decode(&page),(Load::Loaded,Some(Image {generation:5,config:cfg})));
    let plca=if cfg!(feature = "t1s") {[0,255,8,32,0,128]} else {[0;6]};
    assert_eq!(Config::DEFAULT.plca(),plca);
}
#[cfg(switching)]
#[test]
fn default_port_kinds_give_the_same_isolated_ports_as_explicit_masks() {
    use crate::{switch::Switch,port::Port};
    let (masks,mirrors)=Config::DEFAULT.switch();
    assert_eq!(c::KIND_BY_PORT,if cfg!(feature = "10base-t") {[0,6,4]} else {[0,2,4]});
    assert_eq!(masks,[7,3,5]);assert_eq!(mirrors,[0;3]);
    let mut old=Switch::new();old.apply_masks([6,1,1],[0;3]);let mut new=Switch::new();
    let ports=[Port::Usb,Port::T1l,Port::T1s];
    for (i,port) in ports.into_iter().enumerate() {
        old.set_available(port,true);new.set_available(port,true);
        for dst in 0..3 {if i!=dst && (i==0 || dst==0) {assert!(new.set_forward(i as u8,dst as u8,masks[i]&(1<<dst)!=0));}}
    }
    for n in 0..2 {
        for (i,port) in ports.into_iter().enumerate() {
            for target in 0..4 {
                let mut f=[0u8;60];f[6..12].copy_from_slice(&[2,0,0,0,0,i as u8]);
                let da=if target==3 {[255;6]}else{[2,0,0,0,0,target]};
                f[..6].copy_from_slice(&da);
                let mask=old.decide(port,&f,n);assert_eq!(new.decide(port,&f,n),mask);
                assert_eq!(mask&port.bit(),0); // Self bits never produce a reflected copy.
                if port==Port::T1l {assert_eq!(mask&Port::T1s.bit(),0);}
                if port==Port::T1s {assert_eq!(mask&Port::T1l.bit(),0);}
            }
        }
    }
}
// The internal switch, `switch_internal_t1s`, stores the MAC port as internal-10 and has
// no T1L setting.
#[cfg(all(feature = "10base-t", switching))]
#[test]
fn the_internal_switch_stores_its_own_composition() {
    assert_eq!(c::FW_NAME,b"switch_internal_t1s");
    let d=Config::DEFAULT.0;
    assert_eq!([d[0],d[8],d[11],d[16],d[24]],[7,0,0,5,3]);
}
// A bridge stores its own composition name and no switch masks.
#[cfg(not(switching))]
#[test]
fn each_bridge_stores_its_own_composition() {
    let name: &[u8]=if cfg!(feature = "t1s") {b"bridge_spi_t1s"}
        else if cfg!(feature = "10base-t") {b"bridge_internal"} else {b"bridge_rmii_t1l"};
    assert_eq!(c::FW_NAME,name);
    assert_eq!(Config::DEFAULT.switch(),([0;3],[0;3]));
    assert_eq!(Config::DEFAULT.0[36],0,"no MAC-move threshold in a bridge");
}
