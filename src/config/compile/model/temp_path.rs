use std::borrow::Cow;
use std::path::Path;

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempPathConfig {
    pub path: PathBuf,
    pub levels: [usize; 3],
}

impl TempPathConfig {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            levels: [0; 3],
        }
    }

    pub fn as_borrowed(&self) -> TempPath<'_> {
        TempPath::borrowed(self)
    }

    pub fn as_ref(&self) -> TempPathRef<'_> {
        TempPathRef {
            path: self.path.as_path(),
            levels: self.levels,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TempPathRef<'a> {
    pub path: &'a Path,
    pub levels: [usize; 3],
}

impl<'a> From<&'a TempPathConfig> for TempPathRef<'a> {
    fn from(config: &'a TempPathConfig) -> Self {
        config.as_ref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempPath<'a> {
    pub path: Cow<'a, Path>,
    pub levels: [usize; 3],
}

impl<'a> TempPath<'a> {
    pub fn new(path: PathBuf) -> TempPath<'static> {
        TempPath {
            path: Cow::Owned(path),
            levels: [0; 3],
        }
    }

    pub fn borrowed(config: &'a TempPathConfig) -> Self {
        Self {
            path: Cow::Borrowed(config.path.as_path()),
            levels: config.levels,
        }
    }

    pub fn owned(config: TempPathConfig) -> TempPath<'static> {
        TempPath {
            path: Cow::Owned(config.path),
            levels: config.levels,
        }
    }

    pub fn into_owned(self) -> TempPath<'static> {
        TempPath {
            path: Cow::Owned(self.path.into_owned()),
            levels: self.levels,
        }
    }

    pub fn as_ref(&self) -> TempPathRef<'_> {
        TempPathRef {
            path: self.path.as_ref(),
            levels: self.levels,
        }
    }
}

impl<'a> From<&'a TempPath<'_>> for TempPathRef<'a> {
    fn from(temp_path: &'a TempPath<'_>) -> Self {
        temp_path.as_ref()
    }
}

impl<'a> From<&'a TempPathConfig> for TempPath<'a> {
    fn from(config: &'a TempPathConfig) -> Self {
        Self::borrowed(config)
    }
}

impl From<TempPathConfig> for TempPath<'static> {
    fn from(config: TempPathConfig) -> Self {
        Self::owned(config)
    }
}
