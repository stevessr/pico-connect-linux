//! Mode-aware adaptive encoded resolution; never changes OS display modes.
use std::time::{Duration,Instant};
use crate::proto::ps_rpc::pico_connect::DisplayInfo;
pub(crate) type Size=(u32,u32);
#[derive(Clone,Copy,PartialEq,Eq,Debug)]
pub(crate) enum Pressure { Busy, Healthy, Unknown }
pub(crate) struct AdaptiveResolution {
    pub(crate) baseline:Size, pub(crate) current:Size,
    busy:u8, healthy:u8, changed:Instant,
}
fn valid((w,h):Size)->bool {
    (320..=4096).contains(&w) && (240..=4096).contains(&h) && w%2==0 && h%2==0
}
fn area((w,h):Size)->u64 {u64::from(w)*u64::from(h)}
pub(crate) fn ladder(d:&DisplayInfo,baseline:Size)->Vec<Size> {
    if !d.connected || !valid(baseline) {return vec![];}
    let Some(r)=d.current_resolution.as_ref() else{return vec![];};
    if !r.width.is_finite() || !r.height.is_finite() || r.width<baseline.0 as f32 || r.height<baseline.1 as f32 {return vec![];}
    // If the monitor rotated or changed aspect outside the session, do not
    // reinterpret stale stream dimensions as an eligible resolution ladder.
    let a=f64::from(r.width)*f64::from(baseline.1);
    let b=f64::from(r.height)*f64::from(baseline.0);
    if (a-b).abs()>b*0.01 {return vec![];}
    let mut modes=vec![baseline];
    for r in &d.resolution_list {
        if !r.width.is_finite() || !r.height.is_finite() || r.width.fract()!=0.0 || r.height.fract()!=0.0 {continue;}
        let s=(r.width as u32,r.height as u32);
        let a=u64::from(s.0)*u64::from(baseline.1);
        let b=u64::from(s.1)*u64::from(baseline.0);
        if valid(s) && s.0<=baseline.0 && s.1<=baseline.1 && s.0>=baseline.0/2 && s.1>=baseline.1/2
            && a.abs_diff(b)*100<=b && area(s)*100<=area(baseline)*85 {modes.push(s);}
    }
    modes.sort_unstable_by_key(|&s|(area(s),s));modes.dedup();modes
}
impl AdaptiveResolution {
    pub(crate) fn new(size:Size,now:Instant)->Self{Self{baseline:size,current:size,busy:0,healthy:0,changed:now}}
    pub(crate) fn observe(&mut self,modes:&[Size],pressure:Pressure,now:Instant)->Option<Size>{
        match pressure {
            Pressure::Busy=>{self.busy=self.busy.saturating_add(1);self.healthy=0;}
            Pressure::Healthy=>{self.healthy=self.healthy.saturating_add(1);self.busy=0;}
            Pressure::Unknown=>{self.busy=0;self.healthy=0;}
        }
        if now.saturating_duration_since(self.changed)<Duration::from_secs(15){return None;}
        let i=modes.iter().position(|&s|s==self.current)?;
        if self.busy>=5 && i>0 {Some(modes[i-1])}
        else if self.healthy>=20 && i+1<modes.len(){Some(modes[i+1])}else{None}
    }
    pub(crate) fn applied(&mut self,size:Size,now:Instant){self.current=size;self.changed=now;self.busy=0;self.healthy=0;}
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::ps_rpc::pico_connect::Resolution;
    fn r(w:f32,h:f32)->Resolution{Resolution{width:w,height:h,scale:1.0}}
    #[test]fn supported_modes(){
        let d=DisplayInfo{connected:true,current_resolution:Some(r(2560.,1440.)),resolution_list:vec![r(1920.,1080.),r(1280.,720.),r(1600.,1200.),r(3840.,2160.),r(f32::NAN,720.)],..Default::default()};
        assert_eq!(ladder(&d,(2560,1440)),vec![(1280,720),(1920,1080),(2560,1440)]);
        let d=DisplayInfo{current_resolution:Some(r(1200.,1920.)),resolution_list:vec![r(800.,1280.),r(720.,1280.)],..d};
        assert_eq!(ladder(&d,(1200,1920)),vec![(800,1280),(1200,1920)]);
    }
    #[test]fn hysteresis(){
        let t=Instant::now();let modes=[(1280,720),(1920,1080),(2560,1440)];let mut s=AdaptiveResolution::new(modes[2],t);
        for i in 1..15{assert_eq!(s.observe(&modes,Pressure::Busy,t+Duration::from_secs(i)),None);}
        assert_eq!(s.observe(&modes,Pressure::Busy,t+Duration::from_secs(15)),Some(modes[1]));
        s.applied(modes[1],t+Duration::from_secs(15));
        for i in 16..40{assert_eq!(s.observe(&modes,Pressure::Unknown,t+Duration::from_secs(i)),None);}
        for i in 40..59{assert_eq!(s.observe(&modes,Pressure::Healthy,t+Duration::from_secs(i)),None);}
        assert_eq!(s.observe(&modes,Pressure::Healthy,t+Duration::from_secs(59)),Some(modes[2]));
    }
}
