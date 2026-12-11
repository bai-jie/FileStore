import { api, size, type Listing, type Status } from '../api'
import { useLoad, type Page } from '../common'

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

function Card({ title, value, sub }: { title: string; value: string; sub?: string }) {
  return (
    <div className="card">
      <div className="muted">{title}</div>
      <div className="n">{value}</div>
      {sub && <div className="muted">{sub}</div>}
    </div>
  )
}

export function Overview({ go }: { go: (p: Page) => void }) {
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
