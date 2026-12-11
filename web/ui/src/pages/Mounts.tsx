import { useState } from 'react'
import { api, post, type Browse, type MountsInfo } from '../api'
import { useLoad, type Notify } from '../common'

/** 选服务器上的一个目录：服务端列出子目录，这里画选择框（浏览器自己的文件选择器拿不到真实路径）。 */
function DirPicker({ start, onPick, onClose, notify }: { start: string; onPick: (p: string) => void; onClose: () => void; notify: Notify }) {
  const [path, setPath] = useState(start)
  const [name, setName] = useState('')
  const dir = useLoad(() => api<Browse>('/api/browse?' + new URLSearchParams({ path })))
  const sep = dir.data?.path.includes('\\') ? '\\' : '/'
  const join = (base: string, n: string) => (base.endsWith(sep) ? base + n : base + sep + n)
  const make = async () => {
    try {
      await post('/api/browse/mkdir', { path: dir.data!.path, name })
      setPath(join(dir.data!.path, name))
      setName('')
    } catch (e) {
      notify((e as Error).message, true)
    }
  }
  return (
    <div className="modal" onClick={onClose}>
      <div className="modal-body" onClick={(e) => e.stopPropagation()}>
        <h3>选择挂载点（在运行服务的这台机器上）</h3>
        {dir.error && <p className="bad">{dir.error}</p>}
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
                  <a className="l" onClick={() => setPath(dir.data!.path ? join(dir.data!.path, d) : d)}>📁 {d}</a>
                </div>
              ))}
            </div>
            {dir.data.path && (
              <div className="row">
                <input placeholder="新建文件夹" value={name} onChange={(e) => setName(e.target.value)} />
                <button disabled={!name} onClick={make}>新建</button>
              </div>
            )}
            {dir.data.path && !dir.data.empty && <p className="warn">这个目录不是空的，挂上去会盖住里面原来的内容，所以不能选它。</p>}
          </>
        )}
        <div className="row">
          <button disabled={!dir.data?.path || !dir.data.empty} onClick={() => onPick(dir.data!.path)}>选择这个目录</button>
          <button onClick={onClose}>取消</button>
        </div>
      </div>
    </div>
  )
}

export function Mounts({ notify }: { notify: Notify }) {
  const info = useLoad(() => api<MountsInfo>('/api/mounts'), 3000)
  const [mountpoint, setMountpoint] = useState('')
  const [subtree, setSubtree] = useState('/')
  const [readOnly, setReadOnly] = useState(false)
  const [picking, setPicking] = useState(false)
  const d = info.data
  if (info.error) return <p className="bad">{info.error}</p>
  if (!d) return <p className="muted">加载中…</p>
  const mount = async () => {
    try {
      const q: Record<string, string | number> = { mountpoint, subtree: subtree || '/' }
      if (readOnly) q.read_only = 1
      await post('/api/mounts/mount', q)
      notify(`已挂载 ${mountpoint}`)
      setMountpoint('')
      info.reload()
    } catch (e) {
      notify((e as Error).message, true)
    }
  }
  const umount = async (mp: string) => {
    if (!confirm(`卸载 ${mp}？正在使用它的程序会出错。`)) return
    try {
      await post('/api/mounts/umount', { mountpoint: mp })
      notify(`已卸载 ${mp}`)
      info.reload()
    } catch (e) {
      notify((e as Error).message, true)
    }
  }
  return (
    <>
      <h3>挂载</h3>
      <p className="muted">
        挂载发生在运行服务的这台机器{d.host && <>（<b>{d.host}</b>）</>}上，不是你现在用的浏览器所在的机器。
        挂载后，这台机器上的程序就能像用普通目录一样用文件系统；可以同时挂多个，每个可以只挂其中一个子目录。
      </p>
      {!d.supported && (
        <p className="warn">
          {d.platform === 'windows'
            ? '这个版本不带挂载。Windows 上挂载需要先安装 WinFsp，并使用带 winfsp 特性的版本。'
            : '这个版本在这个系统上不能挂载。'}
          也可以在系统里连接 WebDAV 地址：<code>{location.origin}/dav/</code>
        </p>
      )}
      {d.supported && !d.allowed && (
        <p className="warn">
          没有设置登录时，只有本机能管理挂载。要从别处使用，请设置环境变量 <code>FILESTORE_AUTH=用户名:密码</code> 后重启服务。
        </p>
      )}
      {d.supported && d.allowed && (
        <>
          <table>
            <thead>
              <tr><th>挂载点</th><th>文件系统里的位置</th><th>模式</th><th></th></tr>
            </thead>
            <tbody>
              {d.mounts.length === 0 && (
                <tr><td colSpan={4} className="muted">还没有挂载</td></tr>
              )}
              {d.mounts.map((m) => (
                <tr key={m.mountpoint}>
                  <td><code>{m.mountpoint}</code></td>
                  <td><code>{m.subtree}</code></td>
                  <td>{m.read_only ? '只读' : '读写'}</td>
                  <td><button className="danger" onClick={() => umount(m.mountpoint)}>卸载</button></td>
                </tr>
              ))}
            </tbody>
          </table>
          <h3>新建挂载</h3>
          <div className="row">
            {d.platform === 'windows' ? (
              <>
                <select value={d.free_drives.includes(mountpoint) ? mountpoint : ''} onChange={(e) => setMountpoint(e.target.value)}>
                  <option value="">选一个空闲的盘符</option>
                  {d.free_drives.map((x) => <option key={x}>{x}</option>)}
                </select>
                <input placeholder="或者一个还不存在的目录" value={mountpoint} onChange={(e) => setMountpoint(e.target.value)} />
              </>
            ) : (
              <>
                <input placeholder="挂载点（一个空目录的绝对路径）" size={34} value={mountpoint} onChange={(e) => setMountpoint(e.target.value)} />
                <button onClick={() => setPicking(true)}>浏览…</button>
              </>
            )}
            <input placeholder="只挂载这个子目录，/ 是全部" value={subtree} onChange={(e) => setSubtree(e.target.value)} />
            <label><input type="checkbox" checked={readOnly} onChange={(e) => setReadOnly(e.target.checked)} /> 只读</label>
            <button disabled={!mountpoint} onClick={mount}>挂载</button>
          </div>
        </>
      )}
      {picking && (
        <DirPicker
          start={mountpoint.startsWith('/') ? mountpoint.replace(/\/[^/]*$/, '') || '/' : ''}
          notify={notify}
          onClose={() => setPicking(false)}
          onPick={(p) => {
            setMountpoint(p)
            setPicking(false)
          }}
        />
      )}
    </>
  )
}
