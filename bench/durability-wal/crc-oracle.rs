#[path="iotadb-log/src/crc32.rs"] mod crc32;
fn main(){for seed in 0u32..32{for n in [0usize,1,7,8,9,15,16,31,63,64,65,127,255,256,4095,4096,4097,65535,65536,65537] {let mut rng=seed+1;let v=(0..n).map(|_|{rng^=rng<<13;rng^=rng>>17;rng^=rng<<5;rng as u8}).collect::<Vec<_>>();println!("{seed},{n},{:08x}",crc32::crc32(&v));}}}
