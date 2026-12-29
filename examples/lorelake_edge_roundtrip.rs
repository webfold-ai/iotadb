use iotadb::s3_loop::{Client, Stats, probe, publish, replicate, cold_start, query_serve, RefUpdate};
use iotadb::{Lorelake,IndexInput,IndexKind};
fn main() -> Result<(),Box<dyn std::error::Error>> {
    let a:Vec<_>=std::env::args().collect();
    let mut c=Client::from_endpoint(&a[1],"lorelake","test-access","test-secret","auto",4)?;
    c.set_bearer_key_file(std::path::Path::new(&a[2]))?;
    let report=probe(&c)?;
    assert!(report.caps.create_if_absent&&report.caps.compare_and_swap);
    assert_eq!(c.capabilities(),report.caps);
    let mut lake=Lorelake::new(64,128,256);
    let first=b"native Lorelake writes a real content-addressed commit.";
    let second=b"Native writes a second indexed version; the edge preserves its exact hash.";
    let mut stats=Stats::default();
    let h1=lake.commit("native/proof",first);
    let reopen=a.get(3).map(String::as_str)==Some("reopen");
    if !reopen {
        let x=publish(&c,&lake,"native/proof",&mut stats)?;
        assert_eq!(x.ref_outcome,RefUpdate::Created);
    }
    let h2=lake.commit_indexed("native/proof",second,&[IndexInput::new(IndexKind::Lex,b"real index bytes",0,1,1)]);
    if !reopen {
        let x=publish(&c,&lake,"native/proof",&mut stats)?;
        assert_eq!(x.ref_outcome,RefUpdate::Swapped);
    }
    let mut receiver=Lorelake::new(64,128,256);
    replicate(&c,"native/proof",&mut receiver,&mut stats)?;
    assert_eq!(receiver.resolve_ref("native/proof").as_deref(),Some(h2.as_str()));
    assert_eq!(receiver.checkout(&h2).as_deref(),Some(&second[..]));
    assert_eq!(receiver.checkout(&h1).as_deref(),Some(&first[..]));
    let mut cold=cold_start(&c,"native/proof",&mut stats)?;
    assert_eq!(cold.chunks_pulled_at_start,0);
    let segments:Vec<_>=cold.lake.get_version(&h2).unwrap().segments(IndexKind::Lex).into_iter().map(|(i,s)|(i,s.clone())).collect();
    assert_eq!(query_serve(&c,&mut cold.lake,&h2,&segments,&mut stats)?,1);
    let mut index=Vec::new();
    assert!(cold.lake.read_chunk_into(&segments[0].1.hash,&mut index));
    assert_eq!(index,b"real index bytes");
    println!("native {}: CAS probe, exact retained versions, cold start, lazy index exact; {} {}",if reopen {"reopen"} else {"publish"},h1,h2);
    Ok(())
}
