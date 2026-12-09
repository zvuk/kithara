mod bytes;
mod packaged;
#[cfg(test)]
#[cfg(not(feature = "ffmpeg"))]
mod tests;

pub(crate) use self::packaged::OfflineEncoder;
