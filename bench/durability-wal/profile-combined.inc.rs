pub fn profile_fused(path:&Path, compact_path:&Path){
 use std::hint::black_box;
 let t=Instant::now();let bytes=std::fs::read(path).unwrap();let read=t.elapsed().as_nanos();
 let t=Instant::now();let mut pos=0;let mut frames=0;
 while pos<bytes.len(){let n=u32::from_be_bytes(bytes[pos..pos+4].try_into().unwrap())as usize;let crc=u32::from_be_bytes(bytes[pos+4..pos+8].try_into().unwrap());assert_eq!(crc,iotadb_log::crc32::crc32(black_box(&bytes[pos+8..pos+8+n])));pos+=8+n;frames+=1;}
 let crc=t.elapsed().as_nanos();drop(bytes);
 let t=Instant::now();let (_log,rows,_)=RowJournal::replay(path).unwrap();let replay=t.elapsed().as_nanos();
 let t=Instant::now();RowJournal::compact(&compact_path.to_path_buf(),&rows).unwrap();let compact=t.elapsed().as_nanos();
 let t=Instant::now();let (_,r,_)=RowJournal::replay(compact_path).unwrap();let compact_replay=t.elapsed().as_nanos();
 assert_eq!(r.live(),rows.live());
 println!("{frames},{read},{crc},{replay},{compact},{compact_replay}");
}
