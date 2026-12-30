fn apply(rows:&mut Rows,entry:Entry){
 match entry{
 Entry::Str(k,v,e)=>{rows.strings.insert(k,(v,e));},
 Entry::List(k,v,e)=>{rows.lists.insert(k,(v,e));},
 Entry::Zset(k,v,e)=>{rows.zsets.insert(k,(v,e));},
 Entry::Hash(k,v,e)=>{rows.hashes.insert(k,(v,e));},
 Entry::Del(k)=>rows.remove(&k),Entry::Flush=>rows.clear()
 }
}
pub fn profile(path:&Path, compact_path:&Path){
 use std::hint::black_box;
 let t=Instant::now();let bytes=std::fs::read(path).unwrap();let read=t.elapsed().as_nanos();
 let t=Instant::now();let mut pos=0;let mut frames=0;
 while pos<bytes.len(){let n=u32::from_be_bytes(bytes[pos..pos+4].try_into().unwrap())as usize;let crc=u32::from_be_bytes(bytes[pos+4..pos+8].try_into().unwrap());assert_eq!(crc,iotadb_log::crc32::crc32(black_box(&bytes[pos+8..pos+8+n])));pos+=8+n;frames+=1;}
 let crc=t.elapsed().as_nanos();let t=Instant::now();let mut rows=Rows::default();let mut pos=0;
 while pos<bytes.len(){let n=u32::from_be_bytes(bytes[pos..pos+4].try_into().unwrap())as usize;apply(&mut rows,decode(black_box(&bytes[pos+8..pos+8+n])).unwrap());pos+=8+n;}
 let parse=t.elapsed().as_nanos();black_box(rows.len());drop(rows);drop(bytes);
 let t=Instant::now();let s=scan_journal(path,iotadb_log::MAX_LEN).unwrap();let scan=t.elapsed().as_nanos();assert_eq!(s.valid_end,s.total);
 let t=Instant::now();let (log,_)=Log::open(FileWriter::open_append(path).unwrap(),path.to_path_buf(),FsyncPolicy::EveryRecord).unwrap();let open=t.elapsed().as_nanos();
 let t=Instant::now();let mut rows=Rows::default();for rec in log.read_from(0){apply(&mut rows,decode(&rec.unwrap().payload).unwrap());}let materialize=t.elapsed().as_nanos();
 let t=Instant::now();RowJournal::compact(&compact_path.to_path_buf(),&rows).unwrap();let compact=t.elapsed().as_nanos();
 let t=Instant::now();let (_,r,_)=RowJournal::replay(compact_path).unwrap();let compact_replay=t.elapsed().as_nanos();
 assert_eq!(r.live(),rows.live());
 println!("{frames},{read},{crc},{parse},{scan},{open},{materialize},{compact},{compact_replay}");
}
