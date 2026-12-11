import { useCallback, useEffect, useRef, useState } from 'react'
import { api, post, size, type Browse, type Entry, type Listing, type Location, type MountsInfo, type Status } from './api'

type Page = 'overview' | 'locations' | 'files' | 'mounts' | 'tasks'
type Notify = (text: string, bad?: boolean) => void

const NAMES: Record<Page, string> = {
  overview: '概览',
  locations: '存储位置',
  files: '文件',
  mounts: '挂载',
  tasks: '任务',
}

/** 定时重新取数据。 */
function useLoad<T>(load: () => Promise<T>, every?: number) {
  const [data, setData] = useState<T>()
  const [error, setError] = useState<string>()
  const loadRef = useRef(load)
  loadRef.current = load
  const reload = useCallback(() => {
    loadRef.current().then(
      (d) => {
        setData(d)
        setError(undefined)
      },
      (e: Error) => setError(e.message),
    )
  }, [])
  useEffect(() => {
    reload()
    if (!every) return
    const t = setInterval(reload, every)
    return () => clearInterval(t)
  }, [reload, every])
  return { data, error, reload }
}

const TILE_CHOICES = [
  { value: 16 * 1024 * 1024, label: '16 MiB：小文件和随机修改多' },
  { value: 64 * 1024 * 1024, label: '64 MiB：推荐，适合大多数情况' },
  { value: 256 * 1024 * 1024, label: '256 MiB：大文件为主' },
]

/** 还没有文件系统时的首屏：解释并创建。 */
function Setup() {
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

/** 概览页顶上的“下一步”：把还没做的事按顺序列出来。 */
function GettingStarted({ status, go }: { status: Status; go: (p: Page) => void }) {
  const root = useLoad(() => api<Listing>('/api/ls?path=/'), 10000)
  if (!root.data) return null
  const hasLocation = status.locations_total > 0
  const hasFiles = root.data.entries.length > 0
  const onlyOne = status.locations_total === 1
  if (hasLocation && hasFiles && !onlyOne) return null
  const Step = ({ done, text, action, page }: { done: boolean; text: string; action: string; page: Page }) => (
    <li className={done ? 'muted' : ''}>
      {done ? '✓ ' : '○ '}
      {text}{' '}
      {!done && (
        <button onClick={() => go(page)} className="link">
          {action}
        </button>
      )}
    </li>
  )
  return (
    <div className="guide">
      <h3>快速开始</h3>
      <ol>
        <Step done text="创建文件系统" action="" page="overview" />
        <Step
          done={hasLocation}
          text="添加一个存储位置：一个本地目录、外置盘或分区"
          action="去添加"
          page="locations"
        />
        <Step done={hasFiles} text="上传第一个文件" action="去文件页" page="files" />
      </ol>
      {hasLocation && onlyOne && (
        <p className="warn">
          现在只有一个存储位置，每份数据只有一个副本，这块盘坏了数据就没了。再添加一个存储位置，
          并在“存储位置”页把“每个 object 存几份”设成 2，系统会自动补齐副本。
        </p>
      )}
    </div>
  )
}

function Main() {
  const [page, setPage] = useState<Page>('overview')
  const [path, setPath] = useState('/')
  const [toast, setToast] = useState<{ text: string; bad: boolean }>()
  const timer = useRef<number>(0)
  const notify: Notify = (text, bad = false) => {
    setToast({ text, bad })
    clearTimeout(timer.current)
    timer.current = window.setTimeout(() => setToast(undefined), 6000)
  }
  return (
    <>
      <header>
        <b>FileStore</b>
        <nav>
          {(Object.keys(NAMES) as Page[]).map((p) => (
            <a key={p} className={p === page ? 'on' : ''} onClick={() => setPage(p)}>
              {NAMES[p]}
            </a>
          ))}
        </nav>
      </header>
      <main>
        {page === 'overview' && <Overview go={setPage} />}
        {page === 'locations' && <Locations notify={notify} />}
        {page === 'files' && <Files path={path} setPath={setPath} notify={notify} />}
        {page === 'mounts' && <Mounts notify={notify} />}
        {page === 'tasks' && <Tasks notify={notify} />}
      </main>
      {toast && <div className={'toast' + (toast.bad ? ' bad' : '')}>{toast.text}</div>}
    </>
  )
}

function Card({ title, value, sub }: { title: string; value: string; sub?: string }) {
  return (
    <div className="card">
      <div className="muted">{title}</div>
      <div className="n">{value}</div>
      {sub && <div className="muted">{sub}</div>}
    </div>
  )
}

function Overview({ go }: { go: (p: Page) => void }) {
  const s = useLoad(() => api<Status>('/api/status'), 5000)
  const ev = useLoad(() => api<string[]>('/api/events'), 5000)
  if (s.error) return <p className="bad">{s.error}</p>
  if (!s.data) return null
  const d = s.data
  return (
    <>
      <GettingStarted status={d} go={go} />
      <p className="muted">
        元数据库：<code>{d.db_path}</code>（记录文件名和目录，请定期备份）
      </p>
      <div className="cards">
        <Card title="存储位置在线" value={`${d.locations_online} / ${d.locations_total}`} />
        <Card title="可用空间" value={size(d.capacity_free)} sub={'总 ' + size(d.capacity_total)} />
        <Card title="内存中未落盘的数据" value={size(d.dirty_bytes)} />
        <Card
          title="只在缓存里的数据"
          value={size(d.cache_only_bytes)}
          sub={`${d.cache_only_objects} 个 object，还没有持久副本`}
        />
      </div>
      {d.cache_only_objects > 0 && (
        <p className="warn">
          提示：有数据目前只有缓存副本。在持久存储位置上线并完成调和之前，这些数据没有持久保障。
        </p>
      )}
      <h3>最近的任务结果</h3>
      {ev.data?.length ? (
        <ul>
          {ev.data
            .slice(-10)
            .reverse()
            .map((e, i) => (
              <li key={i}>{e}</li>
            ))}
        </ul>
      ) : (
        <p className="muted">暂无</p>
      )}
    </>
  )
}

const INTENT_LABEL = { enabled: '启用', 'read-only': '只读', offline: '离线', draining: '排空' } as const

function Locations({ notify }: { notify: Notify }) {
  const { data, error, reload } = useLoad(() => api<Location[]>('/api/locations'), 5000)
  const setIntent = async (l: Location, intent: Location['intent']) => {
    const warn =
      intent === 'offline'
        ? `把 ${l.name} 设为离线意图：系统不会再读写它，数据只剩它一份的文件会读不到。继续？`
        : intent === 'draining'
          ? `排空 ${l.name}：系统会把它上面的数据按放置要求搬到别处，并不再往里写新数据。继续？`
          : null
    if (warn && !confirm(warn)) return
    try {
      await post('/api/location/intent', { name: l.name, intent })
      notify(`${l.name} 的意图已设为 ${INTENT_LABEL[intent]}`)
    } catch (e) {
      notify((e as Error).message, true)
    }
    reload()
  }
  const remove = async (l: Location) => {
    const typed = prompt(
      `移除存储位置 ${l.name} 的记录（里面的文件不会被删除）。\n` +
        (l.only_copy > 0
          ? `注意：有 ${l.only_copy} 个 object 只有这里一份，移除后它们的数据读不到。\n`
          : '') +
        '请输入名称确认：',
    )
    if (typed === null) return
    if (typed !== l.name) return notify('输入与名称不符，没有移除', true)
    const strict = l.intent === 'enabled' || l.intent === 'read-only' || l.replicas > 0 || l.pending_deletes > 0
    let force = false
    if (strict) {
      if (!confirm(`${l.name} 还在使用中或还没排空。强制移除会丢掉这里的副本记录。确定？`)) return
      force = true
    }
    try {
      const r = await post<{ lost: number }>('/api/location/remove', force ? { name: l.name, force: 1 } : { name: l.name })
      notify(r.lost > 0 ? `已移除 ${l.name}，${r.lost} 个 object 的数据现在读不到` : `已移除 ${l.name}`, r.lost > 0)
    } catch (e) {
      notify((e as Error).message, true)
    }
    reload()
  }
  const editTags = async (l: Location) => {
    const cur = Object.entries(l.tags)
      .map(([k, v]) => `${k}=${v}`)
      .join(',')
    const next = prompt('标签（键=值，逗号分隔；留空清除）', cur)
    if (next === null) return
    try {
      await post('/api/location/tags', { name: l.name, tags: next })
      notify('标签已更新')
    } catch (e) {
      notify((e as Error).message, true)
    }
    reload()
  }
  if (error) return <p className="bad">{error}</p>
  if (!data) return null
  return (
    <>
      <table>
        <thead>
          <tr>
            {['名称', '驱动', '状态', '意图', '标签', '副本', '可用 / 总空间', '最近错误', '操作'].map((t) => (
              <th key={t}>{t}</th>
            ))}
          </tr>
        </thead>
        <tbody>
          {data.map((l) => (
            <tr key={l.name}>
              <td>{l.name}</td>
              <td>{l.driver}</td>
              <td className={l.attached && l.online ? 'good' : 'bad'}>
                {!l.attached ? '没有接入' : l.online ? '在线' : '离线'}
              </td>
              <td>{INTENT_LABEL[l.intent]}</td>
              <td>
                {Object.entries(l.tags)
                  .map(([k, v]) => `${k}=${v}`)
                  .join(', ')}{' '}
                <a className="l" onClick={() => editTags(l)}>
                  编辑
                </a>
              </td>
              <td title="只有这一份的 object 数">
                {l.replicas}
                {l.only_copy > 0 && <span className="warn"> （{l.only_copy} 个只有这一份）</span>}
                {l.intent === 'draining' && l.replicas === 0 && l.pending_deletes > 0 && (
                  <span className="muted"> 已搬空，{l.pending_deletes} 个文件等待回收</span>
                )}
              </td>
              <td>
                {size(l.free)} / {size(l.total)}
                {l.total ? (
                  <div className="bar">
                    <i style={{ width: `${Math.max(0, Math.min(100, 100 - ((l.free ?? 0) / l.total) * 100))}%` }} />
                  </div>
                ) : null}
              </td>
              <td className="bad">{l.error ?? ''}</td>
              <td>
                {(Object.keys(INTENT_LABEL) as Location['intent'][])
                  .filter((i) => i !== l.intent)
                  .map((i) => (
                    <button key={i} className={i === 'offline' || i === 'draining' ? 'danger' : ''} onClick={() => setIntent(l, i)}>
                      {INTENT_LABEL[i]}
                    </button>
                  ))}
                <button className="danger" onClick={() => remove(l)}>移除</button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      <AddLocation notify={notify} done={reload} />
      <PolicyPanel notify={notify} />
      <p className="muted">
        意图是你的设置，状态是系统观察到的。排空会把这个存储位置上的数据按放置要求搬走；离线意图让系统不再使用它。
      </p>
    </>
  )
}

function Files({ path, setPath, notify }: { path: string; setPath: (p: string) => void; notify: Notify }) {
  const { data, error, reload } = useLoad(() => api<Listing>('/api/ls?' + new URLSearchParams({ path })), undefined)
  useEffect(reload, [path, reload])
  const file = useRef<HTMLInputElement>(null)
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
  const del = (e: Entry) => {
    const p = join(e.name)
    if (e.kind === 'dir') {
      const typed = prompt(`将递归删除目录 ${p} 及其中所有内容，无法恢复。\n请输入目录名确认：`)
      if (typed === null) return
      if (typed !== e.name) return notify('输入与目录名不符，没有删除', true)
      return run(() => post('/api/delete', { path: p, recursive: 1 }), '已删除')
    }
    if (confirm(`删除文件 ${p}？无法恢复。`)) run(() => post('/api/delete', { path: p }), '已删除')
  }
  const upload = async () => {
    const f = file.current?.files?.[0]
    if (!f) return notify('先选择文件', true)
    const p = join(f.name)
    try {
      await post('/api/upload', { path: p }, f)
      notify('已上传')
    } catch (e) {
      const msg = (e as Error).message
      if (msg.startsWith('已存在') && confirm(`${p} 已存在，覆盖？`)) {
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
      <div className="row">
        <a className="l" onClick={() => setPath('/')}>根</a>
        {parts.map((p, i) => (
          <span key={i}>
            {' / '}
            <a className="l" onClick={() => setPath('/' + parts.slice(0, i + 1).join('/'))}>{p}</a>
          </span>
        ))}
      </div>
      <div className="row">
        <button
          onClick={() => {
            const n = prompt('新目录名')
            if (n) run(() => post('/api/mkdir', { path: join(n) }), '已创建')
          }}
        >
          新建目录
        </button>
        <input type="file" ref={file} />
        <button onClick={upload}>上传</button>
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
                  <a className="l" onClick={() => setPath(join(e.name))}>{e.name}/</a>
                ) : e.kind === 'file' ? (
                  <a className="l" href={'/api/download?' + new URLSearchParams({ path: join(e.name) })}>{e.name}</a>
                ) : (
                  e.name + ' →'
                )}
              </td>
              <td>{e.kind === 'file' ? size(e.length) : ''}</td>
              <td>{new Date(Number(e.mtime)).toLocaleString()}</td>
              <td>
                <button
                  onClick={() => {
                    const n = prompt('改名为（完整路径）', join(e.name))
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

function Mounts({ notify }: { notify: Notify }) {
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

const TASKS: { name: string; label: string; desc: string; warn?: string }[] = [
  { name: 'reconcile', label: '调和', desc: '按放置策略补齐缺的副本、移除多余的副本' },
  { name: 'reclaim', label: '回收', desc: '删除已经没有引用、过了宽限期的 object' },
  { name: 'evict', label: '淘汰缓存', desc: '去掉过期的缓存副本（只有缓存副本的数据不会被淘汰）' },
  { name: 'check', label: '核对', desc: '读出每个副本，核对大小和校验和（只检查，不改动）' },
  {
    name: 'repair',
    label: '核对并修复',
    desc: '核对，并去掉已确认损坏、且有完好副本的副本记录',
    warn: '修复会去掉损坏副本的记录。只有存在另一份校验通过的副本时才会去掉。继续？',
  },
]

function Tasks({ notify }: { notify: Notify }) {
  const [busy, setBusy] = useState<string>()
  const run = async (t: (typeof TASKS)[number]) => {
    if (t.warn && !confirm(t.warn)) return
    setBusy(t.name)
    try {
      const r = await post<{ message: string }>('/api/maintain', { task: t.name })
      notify(r.message)
    } catch (e) {
      notify((e as Error).message, true)
    }
    setBusy(undefined)
  }
  return (
    <>
      <table>
        <tbody>
          {TASKS.map((t) => (
            <tr key={t.name}>
              <td>{t.label}</td>
              <td className="muted">{t.desc}</td>
              <td>
                <button className={t.warn ? 'danger' : ''} disabled={busy !== undefined} onClick={() => run(t)}>
                  {busy === t.name ? '运行中…' : '运行'}
                </button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      <p className="muted">后台线程在存储位置状态变化时会自动调和，并定期回收和淘汰；这里是手动触发。</p>
    </>
  )
}

function AddLocation({ notify, done }: { notify: Notify; done: () => void }) {
  const drivers = useLoad(() => api<{ name: string; description: string }[]>('/api/drivers'))
  const [name, setName] = useState('')
  const [driver, setDriver] = useState('')
  const [config, setConfig] = useState('')
  const chosen = driver || drivers.data?.[0]?.name || ''
  const submit = async () => {
    try {
      await post('/api/location/add', { name, driver: chosen, config })
      notify(`已添加并接入 ${name}`)
      setName('')
      setConfig('')
      done()
    } catch (e) {
      notify((e as Error).message, true)
    }
  }
  return (
    <>
      <h3>添加存储位置</h3>
      <div className="row">
        <input placeholder="名称" value={name} onChange={(e) => setName(e.target.value)} />
        <select value={chosen} onChange={(e) => setDriver(e.target.value)}>
          {drivers.data?.map((d) => (
            <option key={d.name} value={d.name} title={d.description}>{d.name}</option>
          ))}
        </select>
        <textarea
          placeholder={'配置，一行一个 键=值，例如\npath=/mnt/disk1'}
          value={config}
          onChange={(e) => setConfig(e.target.value)}
          rows={2}
        />
        <button disabled={!name || !chosen} onClick={submit}>添加</button>
      </div>
    </>
  )
}

interface Policy {
  copies: number
  spread: string | null
  read_cache: string | null
  write_cache: string | null
  cache_ttl: number
}

function PolicyPanel({ notify }: { notify: Notify }) {
  const { data, reload } = useLoad(() => api<Policy>('/api/policy'))
  const [f, setF] = useState<{ copies: string; spread: string; read: string; write: string; ttl: string }>()
  useEffect(() => {
    if (data)
      setF({
        copies: String(data.copies),
        spread: data.spread ?? '',
        read: data.read_cache ?? '',
        write: data.write_cache ?? '',
        ttl: String(data.cache_ttl),
      })
  }, [data])
  if (!f) return null
  const set = (k: keyof typeof f) => (e: { target: { value: string } }) => setF({ ...f, [k]: e.target.value })
  const save = async () => {
    if (f.write && !confirm('写缓存让写入先只落在缓存位置，持久副本之后才补齐；在补齐之前数据没有持久保障。继续？')) return
    try {
      await post('/api/policy', {
        copies: f.copies,
        spread: f.spread,
        read_cache: f.read,
        write_cache: f.write,
        cache_ttl: f.ttl,
      })
      notify('策略已保存')
    } catch (e) {
      notify((e as Error).message, true)
    }
    reload()
  }
  return (
    <>
      <h3>放置策略</h3>
      <div className="row">
        <label>每个 object 存几份 <input size={3} value={f.copies} onChange={set('copies')} /></label>
        <label>分散标签 <input size={10} value={f.spread} onChange={set('spread')} placeholder="例如 disk" /></label>
      </div>
      <div className="row">
        <label>读缓存位置 <input size={14} value={f.read} onChange={set('read')} placeholder="标签=值，留空不用" /></label>
        <label>写缓存位置 <input size={14} value={f.write} onChange={set('write')} placeholder="标签=值，留空不用" /></label>
        <label>缓存有效期（秒） <input size={9} value={f.ttl} onChange={set('ttl')} /></label>
        <button onClick={save}>保存</button>
      </div>
    </>
  )
}

export default function App() {
  const [needed, setNeeded] = useState<boolean>()
  useEffect(() => {
    api<{ needed: boolean }>('/api/setup').then(
      (r) => setNeeded(r.needed),
      () => setNeeded(false),
    )
  }, [])
  if (needed === undefined) return null
  return needed ? <Setup /> : <Main />
}
