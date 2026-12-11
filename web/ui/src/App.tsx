import { useEffect, useRef, useState } from 'react'
import { api } from './api'
import { DialogHost } from './components/dialog'
import { NAMES, type Notify, type Page } from './common'
import { Files } from './pages/Files'
import { Locations } from './pages/Locations'
import { Mounts } from './pages/Mounts'
import { Overview } from './pages/Overview'
import { Setup } from './pages/Setup'
import { Tasks } from './pages/Tasks'

function Main() {
  const [page, setPage] = useState<Page>('overview')
  const [path, setPath] = useState('/')
  const [toast, setToast] = useState<{ text: string; bad: boolean }>()
  const timer = useRef<number>(0)
  const notify: Notify = (text, bad = false) => {
    setToast({ text, bad })
    clearTimeout(timer.current)
    // 错误要看清再关，不自动消失；成功的提示几秒后收起
    if (!bad) timer.current = window.setTimeout(() => setToast(undefined), 4000)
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
      <DialogHost />
      {toast && (
        <div className={'toast' + (toast.bad ? ' bad' : '')} role={toast.bad ? 'alert' : 'status'}>
          <span>{toast.text}</span>
          <button className="x" aria-label="关闭" onClick={() => setToast(undefined)}>×</button>
        </div>
      )}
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
