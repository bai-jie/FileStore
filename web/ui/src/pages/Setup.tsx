import { useState } from 'react'
import { api, post } from '../api'
import { useLoad } from '../common'

const TILE_CHOICES = [
  { value: 16 * 1024 * 1024, label: '16 MiB：小文件和随机修改多' },
  { value: 64 * 1024 * 1024, label: '64 MiB：推荐，适合大多数情况' },
  { value: 256 * 1024 * 1024, label: '256 MiB：大文件为主' },
]

/** 还没有文件系统时的首屏：解释并创建。 */
export function Setup() {
  const [tile, setTile] = useState(64 * 1024 * 1024)
  const [state, setState] = useState<'idle' | 'creating' | 'starting'>('idle')
  const [error, setError] = useState<string>()
  const info = useLoad(() => api<{ db_path: string; can_choose_path: boolean }>('/api/setup'))
  const [path, setPath] = useState<string>()
  const dbPath = path ?? info.data?.db_path ?? ''
  const create = async () => {
    setState('creating')
    setError(undefined)
    try {
      const q: Record<string, string | number> = { tile_size: tile }
      if (path !== undefined && path !== info.data?.db_path) q.path = path
      await post('/api/setup/create', q)
    } catch (e) {
      setError((e as Error).message)
      setState('idle')
      return
    }
    // 服务换成正常模式需要一小会儿，等它好了再刷新。
    setState('starting')
    const wait = async () => {
      for (let i = 0; i < 60; i++) {
        try {
          const r = await api<{ needed: boolean }>('/api/setup')
          if (!r.needed) return location.reload()
        } catch {
          /* 切换瞬间连不上，继续等 */
        }
        await new Promise((r) => setTimeout(r, 500))
      }
      setError('等待服务启动超时，请刷新页面')
      setState('idle')
    }
    void wait()
  }
  return (
    <main className="setup">
      <h2>欢迎使用 FileStore</h2>
      <p>
        这里还没有文件系统。FileStore 把多块盘、分区或网盘合成一个目录树；文件放在哪些存储位置上由你决定，
        盘离线时目录结构仍然可以浏览。
      </p>
      <p>
        先创建文件系统，然后添加第一个存储位置（比如一个本地目录或一块外置盘），就可以上传文件了。
      </p>
      <h3>元数据库</h3>
      <p>
        文件系统的所有管理信息都存在一个文件里，叫<b>元数据库</b>：每个文件的名字、目录结构，以及它存在哪些存储位置上。
        存储位置里只有文件内容的碎片，<b>没有这个文件就还原不出原来的目录和文件名</b>。所以请放在可靠的位置，
        并定期备份（命令行 <code>filestore metadata backup</code>，或把它所在的目录纳入你的备份）。
        注意：这个备份只有元数据；文件内容靠多副本保护，不在这个备份里。
      </p>
      {info.data?.can_choose_path ? (
        <p>
          <input
            style={{ width: '100%' }}
            value={dbPath}
            onChange={(e) => setPath(e.target.value)}
            disabled={state !== 'idle'}
            spellCheck={false}
          />
          <span className="muted">默认放在这里，一般不用改；要改请写绝对路径，文件不能已经存在。</span>
        </p>
      ) : (
        <p>
          将创建在：<code>{dbPath}</code>
          <br />
          <span className="muted">要换位置，请用 --db 参数重新启动。</span>
        </p>
      )}
      <h3>分块大小</h3>
      <p className="muted">
        文件按这个大小切成块来管理。<b>创建之后不能再改</b>；不确定就用推荐值。
      </p>
      <p>
        <select value={tile} onChange={(e) => setTile(Number(e.target.value))} disabled={state !== 'idle'}>
          {TILE_CHOICES.map((c) => (
            <option key={c.value} value={c.value}>
              {c.label}
            </option>
          ))}
        </select>
      </p>
      {error && <p className="bad">{error}</p>}
      <button onClick={create} disabled={state !== 'idle'}>
        {state === 'idle' ? '创建文件系统' : state === 'creating' ? '正在创建…' : '正在启动…'}
      </button>
    </main>
  )
}
