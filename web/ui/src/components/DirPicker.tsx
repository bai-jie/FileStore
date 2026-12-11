import { useEffect, useState } from 'react'
import { FolderIcon } from './icons'
import { api, post, type Browse } from '../api'
import { useLoad } from '../common'

/** 选服务器上的一个目录：服务端列出子目录，这里画选择框（浏览器自己的文件选择器拿不到真实路径）。 */
export function DirPicker({ title, emptyOnly, start, onPick, onClose }: { title: string; emptyOnly?: boolean; start: string; onPick: (p: string) => void; onClose: () => void }) {
  const [path, setPath] = useState(start)
  const [name, setName] = useState('')
  const [fail, setFail] = useState('')
  const dir = useLoad(() => api<Browse>('/api/browse?' + new URLSearchParams({ path })))
  // 进入别的目录时重新列出（useLoad 只在出现时取一次）
  useEffect(() => {
    setFail('')
    dir.reload()
  }, [path, dir.reload])
  const sep = dir.data?.path.includes('\\') ? '\\' : '/'
  const join = (base: string, n: string) => (base.endsWith(sep) ? base + n : base + sep + n)
  const make = async () => {
    setFail('')
    try {
      await post('/api/browse/mkdir', { path: dir.data!.path, name })
      setPath(join(dir.data!.path, name))
      setName('')
    } catch (e) {
      setFail((e as Error).message)
    }
  }
  return (
    <div className="modal" onClick={onClose}>
      <div className="modal-body" onClick={(e) => e.stopPropagation()}>
        <h3>{title}</h3>
        <p className="muted">列出的是运行服务的这台机器上的目录。</p>
        {(dir.error || fail) && <p className="alert">{dir.error || fail}</p>}
        {dir.data && (
          <>
            <p>
              <code>{dir.data.path || '（盘符）'}</code>{' '}
              {dir.data.parent != null && <button onClick={() => setPath(dir.data!.parent!)}>上一级</button>}
            </p>
            <div className="dirs">
              {dir.data.dirs.length === 0 && <span className="muted">没有子目录</span>}
              {dir.data.dirs.map((d) => (
                <div key={d}>
                  <a className="l" onClick={() => setPath(dir.data!.path ? join(dir.data!.path, d) : d)}><FolderIcon />{d}</a>
                </div>
              ))}
            </div>
            {dir.data.path && (
              <div className="row">
                <input placeholder="新建文件夹" value={name} onChange={(e) => setName(e.target.value)} />
                <button disabled={!name} onClick={make}>新建</button>
              </div>
            )}
            {emptyOnly && dir.data.path && !dir.data.empty && <p className="warn">这个目录不是空的，挂上去会盖住里面原来的内容，所以不能选它。</p>}
          </>
        )}
        <div className="row end">
          <button className="primary" disabled={!dir.data?.path || (emptyOnly && !dir.data.empty)} onClick={() => onPick(dir.data!.path)}>选择这个目录</button>
          <button onClick={onClose}>取消</button>
        </div>
      </div>
    </div>
  )
}
