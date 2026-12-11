import { useCallback, useEffect, useRef, useState } from 'react'

export type Page = 'overview' | 'locations' | 'files' | 'mounts' | 'tasks'
export type Notify = (text: string, bad?: boolean) => void

export const NAMES: Record<Page, string> = {
  overview: '概览',
  locations: '存储位置',
  files: '文件',
  mounts: '挂载',
  tasks: '任务',
}

/** 定时重新取数据。 */
export function useLoad<T>(load: () => Promise<T>, every?: number) {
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
