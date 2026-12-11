//! blob（字节串）命令。

use filestore_core::data::{BlobId, DataLayer};

use crate::cli::{BlobCommand, Failure};
use crate::files;

pub(crate) fn blob_id(s: &str) -> Result<BlobId, Failure> {
    BlobId::parse(s).ok_or_else(|| format!("不是有效的 blob id：{s}"))
}

pub(crate) fn blob(layer: &DataLayer, cmd: BlobCommand, io: &mut files::Io) -> Result<(), Failure> {
    use files::outln;
    let e = |e: filestore_core::data::DataError| e.to_string();
    match cmd {
        BlobCommand::Create => outln!(io, "{}", layer.create().map_err(e)?),
        BlobCommand::List => {
            for id in layer.list().map_err(e)? {
                outln!(io, "{id}");
            }
        }
        BlobCommand::Length { id } => outln!(io, "{}", layer.length(blob_id(&id)?).map_err(e)?),
        BlobCommand::Read {
            id,
            offset,
            length,
            out,
        } => {
            let id = blob_id(&id)?;
            let total = layer.length(id).map_err(e)?;
            let len = length.unwrap_or_else(|| total.saturating_sub(offset));
            let data = layer.read_at(id, offset, len).map_err(e)?;
            match out {
                Some(p) => {
                    std::fs::write(&p, &data).map_err(|x| format!("{}：{x}", p.display()))?
                }
                None => io.out.write_all(&data).map_err(|x| x.to_string())?,
            }
        }
        BlobCommand::Write { id, offset, file } => {
            let id = blob_id(&id)?;
            let mut data = Vec::new();
            match file {
                Some(p) => data = std::fs::read(&p).map_err(|x| format!("{}：{x}", p.display()))?,
                None => {
                    io.stdin.read_to_end(&mut data).map_err(|x| x.to_string())?;
                }
            }
            layer.write_at(id, offset, &data).map_err(e)?;
            layer.flush(id).map_err(e)?;
            outln!(io, "已写入 {} 字节", data.len());
        }
        BlobCommand::Truncate { id, length } => {
            layer.truncate(blob_id(&id)?, length).map_err(e)?;
        }
        BlobCommand::Delete { id } => {
            layer.delete(blob_id(&id)?).map_err(e)?;
        }
    }
    Ok(())
}
