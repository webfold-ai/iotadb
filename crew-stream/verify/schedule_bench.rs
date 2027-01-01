//! Run with rustc -O --edition 2021. This measures scheduling only.
#[path="../../src/tree/packed/route.rs"]
mod route;
use std::{time::Instant,collections::{BTreeMap,BTreeSet},hint::black_box};
fn main(){
 println!("seed,n,edits,scan_ns,delta_ns,scan_slots,delta_slots");
 for seed in 1..=12usize {
 for n in [1000usize,10000,100000] {
 let all:BTreeMap<_,_>=(0..n).map(|i|(format!("s{seed}_{i}"),i)).collect();
 let buckets=n.div_ceil(512).next_power_of_two();
 for edits in [1,10,100] {
 let changed:BTreeMap<_,_>=(0..edits).map(|i|{let k=(seed*337+i*71)%n;(format!("s{seed}_{k}"),k)}).collect();
 let mut result=[(0,0);2];
 for j in 0..2{
 let k=(j+seed)%2;
 let input=if k==0{&all}else{&changed};
 let t=Instant::now();
 let groups=black_box(route::schedule(black_box(input),buckets,false));
 result[k]=(t.elapsed().as_nanos(),groups.len());
 let hits:BTreeSet<_>=groups.values().flatten().filter(|(k,_)|changed.contains_key(*k)).map(|(k,_)|*k).collect();
 assert_eq!(hits,changed.keys().collect());
 }
 println!("{seed},{n},{edits},{},{},{},{}",result[0].0,result[1].0,result[0].1,result[1].1);
 }
 }
 }
}
