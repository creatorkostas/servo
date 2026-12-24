/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Keeps the compiled shaders of WebRender on disk, because compiling them takes much of the time
//! to the first paint of a new process.

use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::thread;

use log::warn;
use servo_config::opts;
use webrender::{ProgramBinary, ProgramCache, ProgramCacheObserver, ProgramSourceDigest};

struct ShaderCache {
    directory: PathBuf,
}

/// The cache of this process, or `None` when it has no directory to keep data in.
///
/// These are WebRender's own shaders and not those of pages, so nothing here tells which pages
/// were open. The digest covers the shader source and the name of the graphics card, and the
/// graphics library refuses a program that another version of it compiled.
pub(crate) fn shader_cache() -> Option<Rc<ProgramCache>> {
    let options = opts::get();
    if options.temporary_storage {
        return None;
    }
    let directory = options.config_dir.as_ref()?.join("shaders");
    fs::create_dir_all(&directory).ok()?;
    Some(ProgramCache::new(Some(Box::new(ShaderCache { directory }))))
}

fn file(directory: &Path, digest: &ProgramSourceDigest) -> PathBuf {
    directory.join(digest.to_string())
}

impl ProgramCacheObserver for ShaderCache {
    fn save_shaders_to_disk(&self, entries: Vec<Arc<ProgramBinary>>) {
        let directory = self.directory.clone();
        // This is called while a frame is painted, which should not wait for the disk.
        let _ = thread::Builder::new()
            .name("ShaderCache".into())
            .spawn(move || {
                for entry in entries {
                    let path = file(&directory, entry.source_digest());
                    let Ok(bytes) = postcard::to_stdvec(&*entry) else {
                        continue;
                    };
                    // Another process may read or write the same shader right now.
                    let unfinished = path.with_extension(std::process::id().to_string());
                    if let Err(error) =
                        fs::write(&unfinished, bytes).and_then(|_| fs::rename(&unfinished, &path))
                    {
                        warn!("Could not save a shader: {error}");
                        let _ = fs::remove_file(&unfinished);
                    }
                }
            });
    }

    fn set_startup_shaders(&self, _: Vec<Arc<ProgramBinary>>) {}

    fn try_load_shader_from_disk(&self, digest: &ProgramSourceDigest, cache: &Rc<ProgramCache>) {
        let Ok(bytes) = fs::read(file(&self.directory, digest)) else {
            return;
        };
        match postcard::from_bytes::<ProgramBinary>(&bytes) {
            Ok(program) if program.source_digest() == digest => {
                cache.load_program_binary(Arc::new(program))
            },
            _ => {
                let _ = fs::remove_file(file(&self.directory, digest));
            },
        }
    }

    fn notify_program_binary_failed(&self, program: &Arc<ProgramBinary>) {
        let _ = fs::remove_file(file(&self.directory, program.source_digest()));
    }
}
