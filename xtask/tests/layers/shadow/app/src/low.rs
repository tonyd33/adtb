use crate::all::*;

fn param(held: u8, noted: u8) {
    held(vec![noted]);
}

fn closure() {
    let apply = |mapped| mapped;
    apply((|ended| ended)(ended));
}

fn bound(pick: Option<u8>) {
    let later = later();
    let tail = later;
    tail;
    let Some(unbound) = pick else {
        spared;
        return;
    };
    let Some(spared) = unbound else {
        return;
    };
}

fn arm(pick: Option<u8>, mode: Mode) {
    match pick {
        Some(chosen) if chosen => chosen,
        Some(limit) => limit,
        Some(LIMIT) => 0,
        whole @ Some(armed) => whole,
        None => armed,
    };
    match mode {
        Fast => 1,
        _ => 0,
    };
    if let (Some(seen), Some(kept)) = pick {
        kept
    } else {
        seen
    };
    while let (Some(spun), Some(left)) = pick {
        spun;
    }
    left;
    for (walked, step) in pick {
        step;
    }
    walked;
}

fn binding(pair: Pair) {
    let Pair { field } = pair;
    let shorthand = field;
    Pair { shorthand };
    let ref refd = 1;
    let mut mutd = refd;
    mutd;
    {
        let inblock = 1;
    }
    inblock;
    let thing = 1;
    let typed: thing = thing;
}

impl Pair {
    fn one(&self, meth: u8, gone: u8) {
        meth;
    }

    fn two(&self) {
        gone;
    }
}

fn nested() {
    let inner = 1;
    fn hidden() {
        inner;
    }
}

fn blocks() {
    let viaglob = 1;
    let viaused = 1;
    let viafn = 1;
    {
        use crate::all::*;
        viaglob();
    }
    {
        use crate::all::viaused;
        viaused();
    }
    {
        fn viafn() {}
        viafn();
    }
}
