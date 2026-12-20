/// A value a thread unwinding past it forgets in place of dropping, for one whose drop waits on a
/// simulated process, which runs no more once a thread of it has panicked.
#[derive(Debug)]
pub struct Unwound<T>(Option<T>);

impl<T> Unwound<T> {
    pub fn new(value: T) -> Unwound<T> {
        Unwound(Some(value))
    }

    pub fn get(&self) -> &T {
        self.0.as_ref().expect("the value is held until taken")
    }

    pub fn take(&mut self) -> T {
        self.0.take().expect("the value is held until taken")
    }
}

impl<T> Drop for Unwound<T> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            std::mem::forget(self.0.take());
        }
    }
}
