mod high;
mod low;
mod middle;

type Alias = high::Thing;

pub(crate) use high::build as made;

fn tramp() -> u8 {
    high::build(1).0
}

macro_rules! rooted {
    () => {
        crate::high::build(2).0
    };
}

use rooted;
