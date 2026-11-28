use std::{env,fs,path::PathBuf};
fn main() {
    // Two ports make a switch; T1S with a relay serves it: the firmware's build.rs rules.
    let on=|feature:&str| env::var_os(format!("CARGO_FEATURE_{feature}")).is_some();
    println!("cargo::rustc-check-cfg=cfg(switching, term_relay)");
    if ["T1L","T1S","10BASE_T"].iter().filter(|p| on(p)).count()==2 {println!("cargo::rustc-cfg=switching");}
    if on("T1S") && on("TERM_RELAY") {println!("cargo::rustc-cfg=term_relay");}
    let source=PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../vendor/ch32-hal/src/usbhs/mod.rs");
    println!("cargo:rerun-if-changed={}",source.display());
    let text=fs::read_to_string(source).unwrap();
    let start=text.find("unsafe fn on_interrupt() {").expect("production IRQ entry changed")+"unsafe fn on_interrupt() {".len();
    let end=text[start..].find("\n}\n\npub struct WakeupInterruptHandler").expect("production IRQ boundary changed")+start;
    let (body,tail)=text[start..end].rsplit_once("\n    }").expect("production IRQ closing brace changed");
    assert!(tail.trim().is_empty());
    let output=PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("usbhs_irq.rs");
    let mut generated=format!("unsafe fn irq_dispatch<T: Instance>() {{\n{body}\n}}\n");
    // Compile the real wakeup body too; replace only its EXTI/PFIC boundaries.
    let wake=text.find("for WakeupInterruptHandler<T>").expect("wakeup handler changed");
    let open=text[wake..].find("unsafe fn on_interrupt() {").unwrap()+wake+"unsafe fn on_interrupt() {".len();
    let end=text[open..].find("\n    }\n}").expect("wakeup closing brace")+open;
    let body=text[open..end].replace("crate::pac::EXTI","EXTI")
        .replace("T::WakeupInterrupt::unpend()","ack_pending_wakeup()")
        .replace("<InterruptHandler<T> as interrupt::typelevel::Handler<T::Interrupt>>::on_interrupt()","irq_dispatch::<T>()");
    generated.push_str(&format!("unsafe fn wakeup_dispatch<T: Instance>() {{\n{body}\n}}\n"));
    let begin=text.find("r.int_en().write(|w| {").expect("constructor IRQ mask");
    let open=text[begin..].find('{').unwrap()+begin;
    let close=text[open..].find("\n        });").unwrap()+open;
    generated.push_str(&format!("fn configure_interrupts<T: Instance>() {{T::regs().int_en().write(|w| {{ {} }});}}\n",&text[open+1..close]));
    // Exercise the actual bus transitions as well, without compiling an MCU
    // driver or substituting the enable/clear-halt policy in the adapter.
    for (marker, signature) in [
        ("fn invalidate_endpoint<T: Instance>(index: usize)", "fn invalidate_endpoint<T: Instance>(index: usize)"),
        ("fn endpoint_set_enabled(&mut self, ep_addr: EndpointAddress, enabled: bool)", "fn set_enabled<T: Instance>(ep_addr: EndpointAddress, enabled: bool)"),
        ("fn endpoint_set_stalled(&mut self, ep_addr: EndpointAddress, stalled: bool)", "fn set_stalled<T: Instance>(ep_addr: EndpointAddress, stalled: bool)"),
    ] {
        let begin=text.find(marker).expect("production bus transition changed");
        let open=text[begin..].find('{').unwrap()+begin;
        let mut depth=1;
        let close=text[open+1..].char_indices().find_map(|(i,c)| {
            if c=='{' {depth+=1;} else if c=='}' {depth-=1;}
            (depth==0).then_some(open+1+i)
        }).expect("production bus transition closing brace changed");
        generated.push_str(&format!("{signature} {{\n{}\n}}\n",&text[open+1..close]));
    }
    fs::write(output,generated).unwrap();
    // Compile the DMA IRQ, cancellation and poll code against register-only fakes.
    let source=PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../vendor/ch32-hal/src/dma/dma_bdma.rs");
    println!("cargo:rerun-if-changed={}",source.display());
    let text=fs::read_to_string(source).unwrap();
    fn item(text:&str, marker:&str)->String {
        let start=text.find(marker).expect(marker);
        let open=text[start..].find('{').unwrap()+start;
        let mut depth=1;
        let end=text[open+1..].char_indices().find_map(|(i,c)| {
            if c=='{' {depth+=1;} else if c=='}' {depth-=1;}
            (depth==0).then_some(open+2+i)
        }).expect("DMA item closing brace");
        text[start..end].to_owned()
    }
    let mut dma=item(&text,"pub(crate) struct ChannelState {");
    dma.push_str(&item(&text,"impl ChannelState {"));
    dma.push_str("impl AnyChannel {");
    for marker in ["pub(crate) unsafe fn on_irq(&self)","fn clear_irqs(&self)","fn request_stop(&self)","fn is_running(&self)"] {
        dma.push_str(&item(&text,marker));
    }
    let reset=text.find("state.complete_count.store(0, Ordering::Release);").unwrap();
    let end=text[reset..].find("write_channel(").unwrap()+reset;
    dma.push_str("fn configure(&self) {let state=&STATE[self.id as usize];");
    dma.push_str(&text[reset..end]);
    dma.push_str("}}");
    dma.push_str(&item(&text,"impl<'a> Drop for Transfer<'a>"));
    dma.push_str(&item(&text,"impl<'a> Future for Transfer<'a>"));
    fs::write(PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("dma_irq.rs"),dma).unwrap();
}
