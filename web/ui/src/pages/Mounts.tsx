import { useState } from 'react'
import { api, post, type MountsInfo } from '../api'
import { ask } from '../components/dialog'
import { DirPicker } from '../components/DirPicker'
import { useLoad, type Notify } from '../common'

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
    if (!(await ask.confirm(`卸载 ${mp}？正在使用它的程序会出错。`, { danger: true }))) return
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
            <button className="primary" disabled={!mountpoint} onClick={mount}>挂载</button>
          </div>
        </>
      )}
      {picking && (
        <DirPicker
          title="选择挂载点"
          emptyOnly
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
