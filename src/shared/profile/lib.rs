use {
    crate::{
        cli,
        shared::{SortVec, extend_sortvec},
    },
    bitcode::{Decode, Encode},
    serde::{Deserialize, Serialize},
};

#[derive(Default, Deserialize, Serialize, PartialEq, Eq, Clone, Debug, Decode, Encode)]
#[serde(deny_unknown_fields, default)]
pub struct Libraries {
    pub no_sof: Option<bool>,

    /// The library roots to search. Borrows the definitions from /etc/antimony.conf
    pub roots: Option<SortVec<String>>,

    /// Files and Wildcards matching files.
    pub files: Option<SortVec<String>>,

    /// Directories and Wildcards matching directories.
    pub directories: Option<SortVec<String>>,

    /// Scan the profile's home folder, if it exists, for libraries.
    /// Useful if your application installs binaries in its home
    /// (For compilers and launchers)
    pub scan_home: Option<bool>,
}
impl Libraries {
    /// Merge two file set together.
    pub fn merge(&mut self, libraries: Self) {
        if self.no_sof.is_none() {
            self.no_sof = libraries.no_sof;
        }
        if self.scan_home.is_none() {
            self.scan_home = libraries.scan_home;
        }

        extend_sortvec(&mut self.roots, libraries.roots);
        extend_sortvec(&mut self.files, libraries.files);
        extend_sortvec(&mut self.directories, libraries.directories);
    }

    /// Construct a file set from the command line.
    pub fn from_args(args: &mut cli::run::Args) -> Option<Self> {
        let mut ret: Option<Self> = None;
        if let Some(files) = args.libraries.take() {
            ret.get_or_insert_default()
                .files
                .get_or_insert_default()
                .merge(files.into());
        }
        if let Some(directories) = args.directories.take() {
            ret.get_or_insert_default()
                .directories
                .get_or_insert_default()
                .merge(directories.into());
        }
        if let Some(roots) = args.roots.take() {
            ret.get_or_insert_default()
                .roots
                .get_or_insert_default()
                .merge(roots.into());
        }
        if let Some(v) = args.no_sof {
            ret.get_or_insert_default().no_sof = Some(v);
        }
        if let Some(v) = args.scan_home {
            ret.get_or_insert_default().scan_home = Some(v);
        }
        ret
    }
}
