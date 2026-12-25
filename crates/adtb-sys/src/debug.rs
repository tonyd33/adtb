/// Implement `Debug` for a type as its name alone, for one whose fields have no `Debug` or must not
/// be printed. The type's generics go before it: `debug_name!([R: Runtime] Still<'_, R>)`.
#[macro_export]
macro_rules! debug_name {
    ($name:ident) => {
        $crate::debug_name!([] $name);
    };
    ([$($generics:tt)*] $name:ident $($args:tt)*) => {
        impl<$($generics)*> ::std::fmt::Debug for $name $($args)* {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        }
    };
}
