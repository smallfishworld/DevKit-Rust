/**
 * 渲染端文本 diff 异步调度器（基于 Web Worker）：
 * - 单例 Worker 复用；快速连续重算时通过 seq 自动丢弃过期结果
 * - Worker 不可用或加载失败时透明降级为本地同步 textDiff
 */
import { onBeforeUnmount } from 'vue'
import type { DiffOpts, TextDiffRes } from '../../../../shared/diff'
import { textDiff } from '../../../../shared/textdiff'
import type { TextDiffWorkerReq, TextDiffWorkerRes } from './textdiff.worker'

export function useTextDiffWorker(): {
  compute: (left: string, right: string, opts: DiffOpts) => Promise<TextDiffRes | null>
  dispose: () => void
} {
  let worker: Worker | null = null
  let workerBroken = false
  let latestSeq = 0
  let pendingResolve: ((res: TextDiffRes | null) => void) | null = null
  let pendingSeq = 0

  function ensureWorker(): Worker | null {
    if (workerBroken || typeof Worker === 'undefined') return null
    if (worker) return worker
    try {
      worker = new Worker(new URL('./textdiff.worker.ts', import.meta.url), { type: 'module' })
      worker.onmessage = (ev: MessageEvent<TextDiffWorkerRes>) => {
        const msg = ev.data
        if (msg.seq !== latestSeq || msg.seq !== pendingSeq) return
        const resolve = pendingResolve
        pendingResolve = null
        if (!resolve) return
        if (msg.ok && msg.result) resolve(msg.result)
        else resolve(null)
      }
      worker.onerror = () => {
        workerBroken = true
        worker?.terminate()
        worker = null
        const resolve = pendingResolve
        pendingResolve = null
        resolve?.(null)
      }
      return worker
    } catch {
      workerBroken = true
      return null
    }
  }

  function compute(left: string, right: string, opts: DiffOpts): Promise<TextDiffRes | null> {
    latestSeq += 1
    const seq = latestSeq
    // 取消上一次仍在排队的调用（返回 null 表示已被新请求替代）
    if (pendingResolve) {
      const prev = pendingResolve
      pendingResolve = null
      prev(null)
    }

    // 小文本（< 60KB）直接本地同步算，零 Worker 序列化开销；大文本走 Worker 不卡 UI
    if (left.length + right.length < 60_000) {
      return Promise.resolve(textDiff(left, right, opts))
    }

    const w = ensureWorker()
    if (!w) {
      return Promise.resolve(textDiff(left, right, opts))
    }

    return new Promise<TextDiffRes | null>((resolve) => {
      pendingSeq = seq
      pendingResolve = resolve
      const req: TextDiffWorkerReq = { seq, left, right, opts }
      w.postMessage(req)
    })
  }

  function dispose(): void {
    if (pendingResolve) {
      const prev = pendingResolve
      pendingResolve = null
      prev(null)
    }
    if (worker) {
      worker.terminate()
      worker = null
    }
  }

  onBeforeUnmount(dispose)

  return { compute, dispose }
}
