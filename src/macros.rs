//! Shared internal declarative macros that eliminate repetitive boilerplate across the backend.

/// Implements `as_str(self) -> &'static str` and `parse(&str) -> Result<Self, Err>` for a
/// unit-variant enum backed by fixed database or protocol strings.
macro_rules! impl_str_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident,
        err = $err_ty:ty,
        unknown = $unknown_expr:expr,
        {
            $($variant:ident => $wire:literal),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        impl $name {
            $vis const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire,)+
                }
            }

            $vis fn parse(value: &str) -> Result<Self, $err_ty> {
                match value {
                    $($wire => Ok(Self::$variant),)+
                    _ => Err($unknown_expr),
                }
            }
        }
    };
}

/// Implements `std::fmt::Display`, `std::error::Error`, and optional `From<Source>` conversions
/// for an error enum without pulling in procedural-macro dependencies.
///
/// Arm syntax (semicolon-separated):
/// - `Self::Unit => "static message";`
/// - `Self::Tuple(err) => "prefix: {err}";`
/// - `Self::Fmt(a, b) => "a={}, b={}", a, b;`
/// - `Self::Wrapped(err) => delegate(err);`
macro_rules! impl_display_error {
    (
        $name:ty {
            $($body:tt)+
        }
        $(
            from {
                $($from_src:ty => $from_variant:ident),+ $(,)?
            }
        )?
    ) => {
        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                impl_display_error!(@match self, f, [] $($body)+)
            }
        }

        impl ::std::error::Error for $name {}

        $(
            $(
                impl ::std::convert::From<$from_src> for $name {
                    fn from(source: $from_src) -> Self {
                        Self::$from_variant(source)
                    }
                }
            )+
        )?
    };
    (@match $self:ident, $f:ident, [$($arms:tt)*]) => {
        match $self {
            $($arms)*
        }
    };
    (@match $self:ident, $f:ident, [$($arms:tt)*] $pat:pat => delegate($val:expr); $($rest:tt)*) => {
        impl_display_error!(
            @match $self, $f,
            [$($arms)* $pat => ::std::fmt::Display::fmt($val, $f),]
            $($rest)*
        )
    };
    (@match $self:ident, $f:ident, [$($arms:tt)*] $pat:pat => delegate($val:expr)) => {
        impl_display_error!(
            @match $self, $f,
            [$($arms)* $pat => ::std::fmt::Display::fmt($val, $f),]
        )
    };
    (@match $self:ident, $f:ident, [$($arms:tt)*] $pat:pat => redact($val:expr) => $fmt:literal $(, $arg:expr)*; $($rest:tt)*) => {
        impl_display_error!(
            @match $self, $f,
            [$($arms)* $pat => { let _ = $val; ::std::write!($f, $fmt $(, $arg)*) },]
            $($rest)*
        )
    };
    (@match $self:ident, $f:ident, [$($arms:tt)*] $pat:pat => redact($val:expr) => $fmt:literal $(, $arg:expr)*) => {
        impl_display_error!(
            @match $self, $f,
            [$($arms)* $pat => { let _ = $val; ::std::write!($f, $fmt $(, $arg)*) },]
        )
    };
    (@match $self:ident, $f:ident, [$($arms:tt)*] $pat:pat => $fmt:literal $(, $arg:expr)*; $($rest:tt)*) => {
        impl_display_error!(
            @match $self, $f,
            [$($arms)* $pat => ::std::write!($f, $fmt $(, $arg)*),]
            $($rest)*
        )
    };
    (@match $self:ident, $f:ident, [$($arms:tt)*] $pat:pat => $fmt:literal $(, $arg:expr)*) => {
        impl_display_error!(
            @match $self, $f,
            [$($arms)* $pat => ::std::write!($f, $fmt $(, $arg)*),]
        )
    };
}
