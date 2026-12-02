use std::rc::Rc;

use crate::{Edition, Result, Source};

pub trait Dependency: input::IntoSource {}
impl<T: input::IntoSource> Dependency for T {}

mod input {
    use super::*;

    pub trait IntoSource {
        fn into_source(self, edition: Edition) -> Result<Rc<Source>>;
    }

    impl IntoSource for Rc<Source> {
        fn into_source(self, _: Edition) -> Result<Rc<Source>> {
            Ok(self)
        }
    }
    impl IntoSource for Source {
        fn into_source(self, _: Edition) -> Result<Rc<Source>> {
            Ok(self.into())
        }
    }
    impl IntoSource for &Source {
        fn into_source(self, edition: Edition) -> Result<Rc<Source>> {
            self.clone().into_source(edition)
        }
    }
    impl IntoSource for &str {
        fn into_source(self, edition: Edition) -> Result<Rc<Source>> {
            Ok(Source::parse(self, edition)?.into())
        }
    }
    impl IntoSource for String {
        fn into_source(self, edition: Edition) -> Result<Rc<Source>> {
            self.as_str().into_source(edition)
        }
    }
}
