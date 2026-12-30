#![doc = include_str!("../README.md")]

use std::{
    cell::RefCell,
    env::temp_dir,
    fmt::Write,
    fs,
    io::{self, Read},
    iter::repeat_with,
    os::unix::fs::{OpenOptionsExt, symlink},
    path::{Path, PathBuf},
};

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("I/O Error: {0}")]
    Io(#[from] io::Error),

    #[cfg(feature = "user")]
    #[error("User Error: {0}")]
    User(#[from] user::Error),
}

thread_local! {
    /// Per-thread RNG for generating unique names seeded from the OS.
    static RNG: RefCell<fastrand::Rng> = RefCell::new({
        let mut rng = fastrand::Rng::new();
        let mut seed = [0u8; 8];
        if let Ok(mut file) = fs::File::open("/dev/urandom") && file.read_exact(&mut seed).is_ok() {
            rng.seed(u64::from_ne_bytes(seed));
        }
        rng
    });
}

/// Generate a unique object in the provided directory.
///
/// # Errors
///
/// Returns an error if a unique name could not be generated
fn unique(dir: &Path) -> Result<String, Error> {
    RNG.with(|rng| {
        let mut rng = rng.borrow_mut();
        for _ in 0..100 {
            let mut instance = String::with_capacity(16);
            repeat_with(|| rng.u8(..))
                .take(8)
                .map(|byte| format!("{byte:02x}"))
                .for_each(|byte| instance.push_str(&byte));

            if !dir.join(&instance).exists() {
                return Ok(instance);
            }
        }

        Err(Error::Io(io::Error::other(
            "Failed to generate unique name".to_owned(),
        )))
    })
}

/// An object is something that exists in the filesystem.
pub trait Object {
    /// Create the object
    ///
    /// ### Errors
    /// If the file cannot be created.
    fn create(&self) -> Result<(), Error>;

    /// Remove the object
    ///
    /// ### Errors
    /// If the file cannot be removed.
    fn remove(&self) -> Result<(), Error>;

    /// Get the parent of the object
    fn path(&self) -> &Path;

    /// Get the name of the object.
    fn name(&self) -> &str;

    /// Get the full path of the object, IE path + name
    fn full(&self) -> PathBuf;
}

/// A trait for Objects that can be created in the `temp::Builder`
pub trait BuilderCreate {
    fn new(path: PathBuf, name: String) -> Self;
}

/// A temporary file.
pub struct File {
    /// The path the file is located in.
    parent: PathBuf,

    /// The name of the file
    name: String,
}
impl Object for File {
    fn create(&self) -> Result<(), Error> {
        fs::create_dir_all(&self.parent)?;

        // Create the file exclusively, with owner-only permissions
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true).mode(0o600);
        opts.open(self.full()).map(|_| ())?;
        Ok(())
    }
    fn remove(&self) -> Result<(), Error> {
        fs::remove_file(self.full())?;
        Ok(())
    }

    fn path(&self) -> &Path {
        &self.parent
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn full(&self) -> PathBuf {
        self.parent.join(&self.name)
    }
}
impl BuilderCreate for File {
    fn new(path: PathBuf, name: String) -> Self {
        Self { parent: path, name }
    }
}

/// A temporary directory
pub struct Directory {
    /// The path the directory in is.
    path: PathBuf,

    /// The name of the directory
    name: String,
}
impl Object for Directory {
    fn create(&self) -> Result<(), Error> {
        // Ensure the parent exists, then create the directory itself
        // exclusively
        fs::create_dir_all(&self.path)?;
        fs::create_dir(self.full())?;
        Ok(())
    }

    fn remove(&self) -> Result<(), Error> {
        fs::remove_dir_all(self.full())?;
        Ok(())
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn full(&self) -> PathBuf {
        self.path.join(&self.name)
    }
}
impl BuilderCreate for Directory {
    fn new(path: PathBuf, name: String) -> Self {
        Self { path, name }
    }
}

/// An instance of a Temporary Object. The Object will be deleted
/// when the Object is dropped.
///
/// Additional Temporary Objects can be associated to an instance,
/// such that they will be tied to the main Object's lifetime and
/// dropped together.
///
/// There is no distinction between Files/Directories/other objects
/// in a Temp. The distinction is only made within the Builder, and
/// it is up to the program to know what kind of object is stored.
pub struct Temp {
    /// The temporary object itself.
    object: Box<dyn Object + Send + Sync>,

    /// Any associated objects, so their lifetimes are bound together.
    associated: Vec<Self>,

    #[cfg(feature = "user")]
    /// The mode the file was created with, so it can be properly destroyed
    mode: user::Mode,
}
impl Temp {
    /// Associate another Temporary Object to the caller. It will
    /// be tied to the caller's lifetime, and dropped with it.
    pub fn associate(&mut self, temp: Self) {
        self.associated.push(temp);
    }

    /// Get the name of the temporary object.
    #[must_use]
    pub fn name(&self) -> &str {
        self.object.name()
    }

    /// Get the path the Temporary Object is located within.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.object.path()
    }

    /// The full path to the object, including its name.
    #[must_use]
    pub fn full(&self) -> PathBuf {
        self.object.full()
    }

    /// Make a Symlink from the Temporary Object. This link will be associated
    /// with the caller, such that the Link will be deleted with the Object.
    ///
    /// ## Errors
    /// `Error::Io`: If the object could not be created.
    /// `Error::User`: If we could not change user.
    pub fn link(
        &mut self,
        link: &Path,

        #[cfg(feature = "user")] mode: user::Mode,
    ) -> Result<(), Error> {
        if let Some(parent) = link.parent()
            && let Some(name) = link.file_name()
        {
            #[cfg(feature = "user")]
            let link_result = user::run_as!(mode, {
                let _ = fs::remove_file(link);

                symlink(self.object.full(), link).map_err(Error::Io)
            });

            #[cfg(not(feature = "user"))]
            let link_result: Result<(), Error> = {
                let _ = fs::remove_file(link);
                symlink(self.object.full(), link).map_err(Error::Io)
            };

            link_result?;

            self.associated.push(Self {
                object: Box::new(File {
                    parent: parent.to_path_buf(),
                    name: name.to_string_lossy().into_owned(),
                }),
                associated: Vec::new(),

                #[cfg(feature = "user")]
                mode,
            });
            Ok(())
        } else {
            Err(Error::Io(io::ErrorKind::NotFound.into()))
        }
    }
}
impl Drop for Temp {
    #[cfg(feature = "user")]
    fn drop(&mut self) {
        let mode = self.mode;
        if let Err(e) = user::run_as!(mode, { self.object.remove() }) {
            match e {
                Error::Io(io) if io.kind() == io::ErrorKind::NotFound => {}
                e => {
                    log::error!(
                        "Failed to remove temporary file {}: {e}",
                        self.full().display()
                    );
                }
            }
        }
    }

    #[cfg(not(feature = "user"))]
    fn drop(&mut self) {
        if let Err(e) = self.object.remove() {
            match e {
                Error::Io(io) if io.kind() == io::ErrorKind::NotFound => {}
                e => {
                    log::error!(
                        "Failed to remove temporary file {}: {e}",
                        self.full().display()
                    );
                }
            }
        }
    }
}

/// Build a new Temporary Object.
///
/// ## Example
///
/// ```rust
/// use std::io::Write;
/// let temp = temp::Builder::new().create::<temp::File>().unwrap();
/// let path = temp.full();
/// let mut file = std::fs::File::open(&path).unwrap();
/// write!(file, "Hello!");
/// drop(temp);
/// assert!(!path.exists());
/// ```
#[derive(Default)]
pub struct Builder {
    /// The name of the object.
    name: Option<String>,

    /// The path to the object
    path: Option<PathBuf>,

    /// The file extension
    extension: Option<String>,

    #[cfg(feature = "user")]
    /// The mode to create the file with.
    mode: Option<user::Mode>,

    /// Whether to create the file on `create()`
    make: bool,
}
impl Builder {
    /// Create a new Builder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            make: true,
            ..Default::default()
        }
    }

    #[cfg(feature = "user")]
    #[must_use]
    /// Set the owner of the Temporary Object.
    pub const fn owner(mut self, mode: user::Mode) -> Self {
        self.mode = Some(mode);
        self
    }

    /// The directory the Temporary Object should reside in.
    /// If not set, defaults to /tmp.
    #[must_use]
    pub fn within(mut self, path: impl Into<PathBuf>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// The name of the Temporary Object. If not set, uses a
    /// randomized, unique string.
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Set an optional extension to the Object.
    #[must_use]
    pub fn extension(mut self, extension: impl Into<String>) -> Self {
        self.extension = Some(extension.into());
        self
    }

    /// Whether to create the Object on `create()`. By default,
    /// the object is created.
    #[must_use]
    pub const fn make(mut self, make_object: bool) -> Self {
        self.make = make_object;
        self
    }

    /// Create the Object, consuming the Builder. The Object is passed as a Template to this
    /// function.
    ///
    /// ## Examples
    ///
    /// Create a new temporary directory
    ///
    /// ```rust
    /// temp::Builder::new().create::<temp::Directory>().unwrap();
    /// ```
    ///
    /// ## Errors
    /// `Error::Io`: If the object could not be created.
    /// `Error::User`: If we could not change user.
    pub fn create<T: BuilderCreate + Object + Send + Sync + 'static>(self) -> Result<Temp, Error> {
        let parent = self.path.unwrap_or_else(temp_dir);
        let mut name = match self.name {
            Some(n) => n,
            None => unique(&parent)?,
        };

        #[cfg(feature = "user")]
        let mode = self.mode.unwrap_or(user::current()?);

        if let Some(extension) = &self.extension {
            let _ = write!(name, ".{extension}");
        }

        let object = T::new(parent, name);

        if self.make {
            #[cfg(feature = "user")]
            user::run_as!(mode, object.create())?;

            #[cfg(not(feature = "user"))]
            object.create()?;
        }
        Ok(Temp {
            object: Box::new(object),
            associated: Vec::new(),

            #[cfg(feature = "user")]
            mode,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    #[test]
    fn test_unique() -> Result<()> {
        let dir = temp_dir();
        let name = unique(&dir)?;
        assert_eq!(name.len(), 16, "expected 8 bytes rendered as hex");
        assert!(name.chars().all(|c| c.is_ascii_hexdigit()));
        Ok(())
    }

    #[test]
    fn test_rand() -> Result<()> {
        let dir = temp_dir();
        let a = unique(&dir)?;
        let b = unique(&dir)?;
        assert_ne!(a, b);
        Ok(())
    }

    #[test]
    fn test_removal() -> Result<()> {
        let dir = temp_dir().join("temp_test_file");
        fs::create_dir_all(&dir)?;

        let temp = {
            let t = Builder::new().within(&dir).create::<File>()?;
            assert!(t.full().exists());
            t
        };
        let path = temp.full();
        drop(temp);
        assert!(!path.exists());

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn test_removal_dir() -> Result<()> {
        let dir = temp_dir().join("temp_test_dir");
        fs::create_dir_all(&dir)?;

        let temp = {
            let t = Builder::new().within(&dir).create::<Directory>()?;
            assert!(t.full().is_dir());
            t
        };
        let path = temp.full();
        drop(temp);
        assert!(!path.exists());

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn test_extension() -> Result<()> {
        let dir = temp_dir().join("temp_test_ext");
        fs::create_dir_all(&dir)?;

        let temp = Builder::new()
            .within(&dir)
            .extension("txt")
            .create::<File>()?;
        assert!(temp.full().exists());
        assert!(
            Path::new(temp.name())
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("txt")),
            "name should end with .txt"
        );
        assert_eq!(temp.name().len(), 16 + ".txt".len());

        drop(temp);
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn test_associated() -> Result<()> {
        let dir = temp_dir().join("temp_test_assoc");
        fs::create_dir_all(&dir)?;

        let mut main = Builder::new().within(&dir).create::<File>()?;
        let assoc = Builder::new().within(&dir).create::<File>()?;
        let assoc_path = assoc.full();
        main.associate(assoc);

        let main_path = main.full();
        drop(main);

        assert!(!main_path.exists());
        assert!(!assoc_path.exists());

        fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
