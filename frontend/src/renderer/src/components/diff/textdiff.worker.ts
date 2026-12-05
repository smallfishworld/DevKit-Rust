/**
 * 文本对比 Web Worker：将大文件 Patience / Myers Diff 计算移出渲染主线程，防止 UI 卡顿。
 */
import type { DiffOpts, TextDiffRes } from '../../../../shared/diff'
import { textDiff } from '../../../../shared/textdiff'

export interface TextDiffWorkerReq {
  seq: number
  left: string
  right: string
  opts: DiffOpts
}

export interface TextDiffWorkerRes {
  seq: number
  ok: boolean
  result?: TextDiffRes
  error?: string
}

const workerScope = globalThis as unknown as {
  onmessage: ((ev: MessageEvent<TextDiffWorkerReq>) => void) | null
  postMessage: (msg: TextDiffWorkerRes) => void
}

workerScope.onmessage = (ev: MessageEvent<TextDiffWorkerReq>) => {
  const { seq, left, right, opts } = ev.data
  try {
    const result = textDiff(left, right, opts)
    workerScope.postMessage({ seq, ok: true, result })
  } catch (err) {
    workerScope.postMessage({
      seq,
      ok: false,
      error: err instanceof Error ? err.message : String(err)
    })
  }
}
