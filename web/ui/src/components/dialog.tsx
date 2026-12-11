import { useEffect, useRef, useState } from 'react'

/** 应用内的确认框和输入框，代替浏览器自带的 confirm/prompt（样式统一，也不会被浏览器拦截）。 */
interface Req {
  text: string
  kind: 'confirm' | 'prompt'
  danger?: boolean
  value?: string
  label?: string
  /** 输入必须与它完全一致才能确定（用于“输入名称确认”）。 */
  match?: string
  /** 不允许留空。 */
  required?: boolean
  resolve: (v: string | boolean | null) => void
}

let show: ((r: Req) => void) | undefined

export const ask = {
  confirm: (text: string, o: { danger?: boolean } = {}) =>
    new Promise<boolean>((resolve) => show?.({ text, kind: 'confirm', ...o, resolve: (v) => resolve(v === true) })),
  prompt: (text: string, o: { value?: string; label?: string; match?: string; required?: boolean; danger?: boolean } = {}) =>
    new Promise<string | null>((resolve) =>
      show?.({ text, kind: 'prompt', ...o, resolve: (v) => resolve(typeof v === 'string' ? v : null) }),
    ),
}

export function DialogHost() {
  const [req, setReq] = useState<Req>()
  const [text, setText] = useState('')
  const input = useRef<HTMLInputElement>(null)
  useEffect(() => {
    show = (r) => {
      setText(r.value ?? '')
      setReq(r)
    }
    return () => {
      show = undefined
    }
  }, [])
  useEffect(() => input.current?.focus(), [req])
  if (!req) return null
  const close = (v: string | boolean | null) => {
    req.resolve(v)
    setReq(undefined)
  }
  const valid = req.kind === 'confirm' || (req.match !== undefined ? text === req.match : !req.required || text.trim() !== '')
  const ok = () => valid && close(req.kind === 'prompt' ? text : true)
  return (
    <div className="modal" onClick={() => close(null)}>
      <div
        className="modal-body small"
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.key === 'Escape') close(null)
          if (e.key === 'Enter') ok()
        }}
      >
        <p className="pre">{req.text}</p>
        {req.kind === 'prompt' && (
          <input ref={input} className="full" placeholder={req.match !== undefined ? `输入 ${req.match}` : undefined} aria-label={req.label ?? req.text} value={text} onChange={(e) => setText(e.target.value)} />
        )}
        <div className="row end">
          <button onClick={() => close(null)}>取消</button>
          <button className={req.danger ? 'primary danger' : 'primary'} disabled={!valid} onClick={ok}>确定</button>
        </div>
      </div>
    </div>
  )
}
