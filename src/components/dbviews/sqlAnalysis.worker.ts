/**
 * Layer 2 of the 3-layer SQL Web Worker architecture: real Vite module Web Worker.
 *
 * Delegates all CST diagnostics, statement range scanning, parameter extraction,
 * and fold-range analysis to the pure DOM-free `sqlAnalysisCore`.
 */

import { analyzeSqlDocument, type SqlAnalysisRequest } from './sqlAnalysisCore'

self.onmessage = (event: MessageEvent<SqlAnalysisRequest>) => {
  const req = event.data
  if (!req || typeof req.seq !== 'number' || typeof req.sql !== 'string') return
  try {
    const result = analyzeSqlDocument(req)
    self.postMessage(result)
  } catch {
    self.postMessage({
      seq: req.seq,
      diagnostics: [],
      statements: [],
      parameters: [],
      foldRanges: [],
      referencedTables: [],
      elapsedMs: 0,
    })
  }
}
