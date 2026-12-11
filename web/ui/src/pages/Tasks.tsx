import { useState } from 'react'
import { post } from '../api'
import { ask } from '../components/dialog'
import { type Notify } from '../common'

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

export function Tasks({ notify }: { notify: Notify }) {
  const [busy, setBusy] = useState<string>()
  const run = async (t: (typeof TASKS)[number]) => {
    if (t.warn && !(await ask.confirm(t.warn, { danger: true }))) return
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
