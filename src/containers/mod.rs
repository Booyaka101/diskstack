pub mod a2r;
pub mod hfe;
pub mod imd;
pub mod kryoflux;
pub mod scp;

use crate::error::Result;
use crate::flux::Flux;

pub trait FluxReader: Sync {
    fn get_track(&self, cyl: usize, head: usize) -> Result<Option<Flux>>;
}
