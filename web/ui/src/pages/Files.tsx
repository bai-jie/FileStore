import { useEffect, useRef, useState } from 'react'
import { api, post, size, type Entry, type Listing } from '../api'
import { FileIcon, FolderIcon } from '../components/icons'
import { ask } from '../components/dialog'
import { useLoad, type Notify } from '../common'

export function Files({ path, setPath, notify }: { path: string; setPath: (p: string) => void; notify: Notify }) {
  const { data, error, reload } = useLoad(() => api<Listing>('/api/ls?' + new URLSearchParams({ path })), undefined)
  useEffect(reload, [path, reload])
  const file = useRef<HTMLInputElement>(null)
  const [picked, setPicked] = useState('')
  const join = (n: string) => (path === '/' ? '' : path) + '/' + n
  const run = async (fn: () => Promise<unknown>, ok: string) => {
    try {
      await fn()
      notify(ok)
    } catch (e) {
      notify((e as Error).message, true)
    }
    reload()
  }
  const del = async (e: Entry) => {
    const p = join(e.name)
    if (e.kind === 'dir') {
      const typed = await ask.prompt(`将递归删除目录 ${p} 及其中所有内容，无法恢复。\n请输入目录名确认：`, { match: e.name, danger: true })
      if (typed === null) return
      return run(() => post('/api/delete', { path: p, recursive: 1 }), '已删除')
    }
    if (await ask.confirm(`删除文件 ${p}？无法恢复。`, { danger: true })) run(() => post('/api/delete', { path: p }), '已删除')
  }
  const upload = async () => {
    const f = file.current?.files?.[0]
    if (!f) return notify('先选择文件', true)
    const p = join(f.name)
    try {
      await post('/api/upload', { path: p }, f)
      notify('已上传')
      setPicked('')
      if (file.current) file.current.value = ''
    } catch (e) {
      const msg = (e as Error).message
      if (msg.startsWith('已存在') && (await ask.confirm(`${p} 已存在，覆盖？`))) {
        await run(() => post('/api/upload', { path: p, overwrite: 1 }, f), '已覆盖')
        return
      }
      notify(msg, true)
    }
    reload()
  }
  if (error) return <p className="bad">{error}</p>
  if (!data) return null
  const parts = path.split('/').filter(Boolean)
  const entries = [...data.entries].sort(
    (a, b) => Number(a.kind !== 'dir') - Number(b.kind !== 'dir') || a.name.localeCompare(b.name),
  )
  return (
    <>
      <div className="crumbs">
        <a className="l" onClick={() => setPath('/')}>全部文件</a>
        {parts.map((p, i) => (
          <span key={i}>
            {'›'}
            <a className="l" onClick={() => setPath('/' + parts.slice(0, i + 1).join('/'))}>{p}</a>
          </span>
        ))}
      </div>
      <div className="row">
        <button
          onClick={async () => {
            const n = await ask.prompt('新目录名', { required: true })
            if (n) run(() => post('/api/mkdir', { path: join(n) }), '已创建')
          }}
        >
          新建目录
        </button>
        <label className="drop">
          <span className="pick">{picked || '选择要上传的文件…'}</span>
          <input type="file" ref={file} onChange={() => setPicked(file.current?.files?.[0]?.name ?? '')} />
        </label>
        <button className="primary" disabled={!picked} onClick={upload}>上传</button>
      </div>
      <table>
        <thead>
          <tr>{['名称', '大小', '修改时间', '操作'].map((t) => <th key={t}>{t}</th>)}</tr>
        </thead>
        <tbody>
          {entries.map((e) => (
            <tr key={e.name}>
              <td>
                {e.kind === 'dir' ? (
                  <a className="l" onClick={() => setPath(join(e.name))}><FolderIcon />{e.name}</a>
                ) : e.kind === 'file' ? (
                  <a className="l" href={'/api/download?' + new URLSearchParams({ path: join(e.name) })}><FileIcon />{e.name}</a>
                ) : (
                  e.name + ' →'
                )}
              </td>
              <td>{e.kind === 'file' ? size(e.length) : ''}</td>
              <td>{new Date(Number(e.mtime)).toLocaleString('zh-CN', { hour12: false })}</td>
              <td>
                <button
                  onClick={async () => {
                    const n = await ask.prompt('改名为（完整路径）', { value: join(e.name), required: true })
                    if (n && n !== join(e.name)) run(() => post('/api/rename', { from: join(e.name), to: n }), '已改名')
                  }}
                >
                  改名
                </button>
                <button className="danger" onClick={() => del(e)}>删除</button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      {!entries.length && <p className="muted">空目录</p>}
    </>
  )
}
