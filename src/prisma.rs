//! Compatibility facade. Pure Prisma JSON import/coercion lives in Wirefold;
//! database persistence and import admission remain with iotaDB and its caller.
pub use wirefold::prisma::*;
