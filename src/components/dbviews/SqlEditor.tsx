/* CodeMirror 6 SQL editor with schema-aware autocomplete (IntelliSense),
 * 3-layer Web Worker analysis, dual-column Gutter play buttons, parameter token
 * highlighting, upward anti-clipping hover cards, Ctrl/Cmd+Click navigation,
 * dialect folding, and server error-position markers. */
import React, { useEffect, useImperativeHandle, useLayoutEffect, useRef, useState, forwardRef } from 'react'
import { useTranslation } from 'react-i18next'
import {
  Decoration,
  EditorView,
  GutterMarker,
  gutter,
  highlightActiveLineGutter,
  keymap,
  lineNumbers,
  placeholder as cmPlaceholder,
  type DecorationSet,
} from '@codemirror/view'
import {
  Compartment,
  EditorState,
  Prec,
  RangeSetBuilder,
  StateEffect,
  StateField,
  type Extension,
} from '@codemirror/state'
import { defaultKeymap, history, historyKeymap, indentWithTab } from '@codemirror/commands'
import { search, searchKeymap, openSearchPanel, closeSearchPanel, searchPanelOpen } from '@codemirror/search'
import {
  autocompletion,
  completionKeymap,
  closeBrackets,
  closeBracketsKeymap,
  acceptCompletion,
  startCompletion,
  type CompletionSource,
} from '@codemirror/autocomplete'
import { linter, lintGutter, lintKeymap, type Diagnostic } from '@codemirror/lint'
import {
  LanguageSupport,
  syntaxHighlighting,
  bracketMatching,
  indentOnInput,
  indentUnit,
  foldGutter,
  foldKeymap,
  foldService,
} from '@codemirror/language'
import { useDatabaseEditorPreferences } from '../../state/databaseEditorPreferences'
import { guardedSqlKeywordCompletion, readySqlCompletion } from './sqlKeywordCompletion'
import type { SQLNamespace } from '@codemirror/lang-sql'
import { scopedSchemaCompletion } from './sqlScopeCompletion'
import { sqlDataTypeCompletion } from './sqlWriteCompletion'
import { sqlSignatureTooltip } from './sqlSignatureTooltip'
import { sqlEditorTheme } from './sqlEditorTheme'
import { dialectFor } from './sqlDialect'
export { dialectFor } from './sqlDialect'
import { catioTheme, catioHighlight } from '../editor/editorTheme'
import { Icon } from '../Icon'
import { editorStats, type EditorStats } from './editorStats'
import { sqlExecutionTarget, type SqlTargetResult } from './sqlExecutionTarget'
import { sqlSearchPhrases } from './sqlSearchPhrases'
import { MetadataNodeActions, type MetadataAction } from '../workbench/MetadataNodeActions'
import {
  scanSqlDocument,
  type SqlAnalysisResponse,
  type SqlFoldRange,
  type SqlStatementSpan,
  type SqlTableReference,
} from './sqlAnalysisCore'
import { extractSqlParameters, type SqlParameterOccurrence } from './sqlParameters'
import { SqlWorkerClient } from './sqlWorkerClient'
import type { SqlDiagnosticSchema } from './sqlDiagnosticAnalysis'
import type { ErrorPosition } from '../../services/types'

export interface SqlHoverTableInfo {
  schema?: string
  table: string
  columns: string[]
  fks?: string[]
  rows?: string
}

export interface SqlEditorProps {
  contextActions?: MetadataAction[]
  contextKey?: string
  code: string
  onChange: (value: string) => void
  minHeight?: number
  target?: string
  /** Nested completion data in lang-sql's `SQLNamespace` shape (schemas -> tables -> columns). */
  schema?: SQLNamespace
  /** Serializable catalog schema forwarded to the SQL analysis Web Worker. */
  diagnosticSchema?: SqlDiagnosticSchema
  /** Lookup table metadata for hover cards & Ctrl/Cmd+Click object navigation. */
  hoverCatalog?: Record<string, SqlHoverTableInfo>
  /** Actual engine/profile for parsing; not the query transport family. */
  engine?: string
  /** Resolve unqualified table names in this namespace. */
  defaultSchema?: string
  /** Invoked on Alt+Enter (the "run query" shortcut). */
  onRun?: () => void
  onRunAll?: () => void
  onTargetChange?: (result: SqlTargetResult) => void
  /** Run just the currently-selected SQL (from the selection toolbar or Alt+Enter with a selection). */
  onRunSelection?: (sql: string) => void
  /** Invoked when the user clicks a Gutter play button on a statement's starting line. */
  onRunStatement?: (sql: string, span: SqlStatementSpan) => void
  /** Invoked when the user clicks a highlighted `.param-tok` parameter token. */
  onParamClick?: (paramName: string) => void
  /** Invoked on Ctrl/Cmd+Click over a recognized table/view identifier. */
  onNavigateObject?: (schema: string | undefined, table: string) => void
  /** Notified whenever the Web Worker completes a fresh analysis snapshot. */
  onAnalysisChange?: (res: SqlAnalysisResponse) => void
  /** Optional server-reported error position to underline inside the editor. */
  errorPosition?: ErrorPosition | null
  /** Selection availability only; the caller reads live text at dispatch time. */
  onSelectionChange?: (hasSelection: boolean) => void
  /** 空文档占位提示(mongo/es 控制台展示各自语法示例)。 */
  placeholder?: string
  /** true -> 非 SQL 模式:不挂 lang-sql(无 SQL 补全),用于 mongo/es 控制台。 */
  plain?: boolean
  /** plain 模式下的自定义补全源(如 mongo shell 补全)。非 plain 时忽略。 */
  completion?: CompletionSource
  /** plain 模式下的语法诊断源(如 redis 命令诊断)。非 plain 时忽略。 */
  lintSource?: (view: EditorView) => Diagnostic[]
  /** 非 plain(SQL)模式下追加的补全源(函数签名 / 外键 JOIN)。 */
  extraCompletion?: CompletionSource
}

/** Imperative handle exposed to parents (e.g. SqlConsole). */
export interface SqlEditorHandle {
  insertAtCursor: (text: string, newLine?: boolean) => string
  getSelectedText: () => string
  getExecutionTarget: (scope: 'current' | 'selection' | 'all') => SqlTargetResult
  selectRange: (from: number, to: number) => void
  openSearch: () => void
  getCursorOffset?: () => number
  getStatements?: () => SqlStatementSpan[]
  jumpToPosition?: (line: number, column: number) => void
}

interface EditorAnalysisOverlay {
  statements: SqlStatementSpan[]
  parameters: SqlParameterOccurrence[]
  foldRanges: SqlFoldRange[]
  referencedTables: SqlTableReference[]
  errorPosition: ErrorPosition | null
}

const EMPTY_OVERLAY: EditorAnalysisOverlay = {
  statements: [],
  parameters: [],
  foldRanges: [],
  referencedTables: [],
  errorPosition: null,
}

const setAnalysisOverlay = StateEffect.define<Partial<EditorAnalysisOverlay>>()

const analysisOverlayField = StateField.define<EditorAnalysisOverlay>({
  create: () => EMPTY_OVERLAY,
  update(value, tr) {
    let next = value
    for (const effect of tr.effects) {
      if (effect.is(setAnalysisOverlay)) {
        next = { ...next, ...effect.value }
      }
    }
    if (tr.docChanged && next.errorPosition) {
      next = { ...next, errorPosition: null }
    }
    return next
  },
})

function buildOverlayDecorations(state: EditorState, overlay: EditorAnalysisOverlay): DecorationSet {
  const docLen = state.doc.length
  const marks: Array<{ from: number; to: number; deco: Decoration }> = []

  for (const p of overlay.parameters) {
    if (p.from >= 0 && p.to > p.from && p.to <= docLen) {
      marks.push({
        from: p.from,
        to: p.to,
        deco: Decoration.mark({
          class: 'param-tok',
          attributes: { 'data-param-name': p.name, title: `:${p.name}` },
        }),
      })
    }
  }

  for (const ref of overlay.referencedTables) {
    if (ref.from >= 0 && ref.to > ref.from && ref.to <= docLen) {
      marks.push({
        from: ref.from,
        to: ref.to,
        deco: Decoration.mark({
          class: 'cm-sql-ident-ref',
          attributes: {
            'data-ident-table': ref.table,
            ...(ref.schema ? { 'data-ident-schema': ref.schema } : {}),
          },
        }),
      })
    }
  }

  if (overlay.errorPosition) {
    const lineNo = Math.min(Math.max(1, overlay.errorPosition.line), state.doc.lines)
    const line = state.doc.line(lineNo)
    const from = Math.min(line.from + Math.max(0, overlay.errorPosition.column - 1), line.to)
    const to = Math.min(Math.max(from + 1, line.to), docLen)
    if (to > from) {
      marks.push({
        from,
        to,
        deco: Decoration.mark({
          class: 'cm-sql-error-pos',
          attributes: { 'data-error-line': String(overlay.errorPosition.line) },
        }),
      })
    }
  }

  marks.sort((a, b) => a.from - b.from || a.to - b.to)
  const builder = new RangeSetBuilder<Decoration>()
  for (const m of marks) {
    builder.add(m.from, m.to, m.deco)
  }
  return builder.finish()
}

const overlayDecorationsField = StateField.define<DecorationSet>({
  create: state => buildOverlayDecorations(state, state.field(analysisOverlayField)),
  update(decos, tr) {
    if (tr.docChanged || tr.effects.some(e => e.is(setAnalysisOverlay))) {
      return buildOverlayDecorations(tr.state, tr.state.field(analysisOverlayField))
    }
    return decos
  },
  provide: field => EditorView.decorations.from(field),
})

class StatementPlayMarker extends GutterMarker {
  constructor(
    private readonly stmt: SqlStatementSpan,
    private readonly label: string,
    private readonly onTrigger: (stmt: SqlStatementSpan) => void,
  ) {
    super()
  }

  eq(other: GutterMarker): boolean {
    return (
      other instanceof StatementPlayMarker &&
      other.stmt.index === this.stmt.index &&
      other.stmt.from === this.stmt.from &&
      other.stmt.to === this.stmt.to
    )
  }

  toDOM(): HTMLElement {
    const btn = document.createElement('button')
    btn.type = 'button'
    btn.className = 'gutter-play'
    btn.dataset.testid = 'sql-gutter-play'
    btn.dataset.statementIndex = String(this.stmt.index)
    btn.title = this.label
    btn.setAttribute('aria-label', this.label)
    btn.innerHTML =
      '<svg width="9" height="9" viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="6 3 20 12 6 21 6 3"/></svg>'
    btn.addEventListener('mousedown', ev => {
      ev.preventDefault()
      ev.stopPropagation()
    })
    btn.addEventListener('click', ev => {
      ev.preventDefault()
      ev.stopPropagation()
      this.onTrigger(this.stmt)
    })
    return btn
  }
}

interface HoverCardState {
  table: string
  schema?: string
  columns: string[]
  fks: string[]
  rows?: string
  anchorRect: { left: number; right: number; top: number; bottom: number }
}

export const SqlEditor = forwardRef<SqlEditorHandle, SqlEditorProps>(function SqlEditor(
  {
    contextActions,
    contextKey,
    code,
    onChange,
    minHeight,
    target = 'SQL',
    schema,
    diagnosticSchema,
    hoverCatalog,
    engine,
    defaultSchema,
    onRun,
    onRunAll,
    onTargetChange,
    onRunSelection,
    onRunStatement,
    onParamClick,
    onNavigateObject,
    onAnalysisChange,
    errorPosition,
    onSelectionChange,
    placeholder,
    plain,
    completion,
    lintSource,
    extraCompletion,
  },
  ref,
) {
  const { t: tr } = useTranslation()
  const hostRef = useRef<HTMLDivElement>(null)
  const rootRef = useRef<HTMLDivElement>(null)
  const hoverCardRef = useRef<HTMLDivElement>(null)
  const viewRef = useRef<EditorView | null>(null)
  const workerClientRef = useRef<SqlWorkerClient | null>(null)
  const latestStatementsRef = useRef<SqlStatementSpan[]>([])
  const sqlCompartment = useRef(new Compartment())
  const searchUiCompartment = useRef(new Compartment())
  const preferencesCompartment = useRef(new Compartment())
  const preferences = useDatabaseEditorPreferences()

  const imeKey = useRef(false)
  const onChangeRef = useRef(onChange)
  onChangeRef.current = onChange
  const onRunRef = useRef(onRun)
  onRunRef.current = onRun
  const onRunAllRef = useRef(onRunAll)
  onRunAllRef.current = onRunAll
  const targetChangeRef = useRef(onTargetChange)
  targetChangeRef.current = onTargetChange
  const plainRef = useRef(plain)
  plainRef.current = plain
  const onRunSelectionRef = useRef(onRunSelection)
  onRunSelectionRef.current = onRunSelection
  const onRunStatementRef = useRef(onRunStatement)
  onRunStatementRef.current = onRunStatement
  const onParamClickRef = useRef(onParamClick)
  onParamClickRef.current = onParamClick
  const onNavigateObjectRef = useRef(onNavigateObject)
  onNavigateObjectRef.current = onNavigateObject
  const onAnalysisChangeRef = useRef(onAnalysisChange)
  onAnalysisChangeRef.current = onAnalysisChange
  const hoverCatalogRef = useRef(hoverCatalog)
  hoverCatalogRef.current = hoverCatalog
  const defaultSchemaRef = useRef(defaultSchema)
  defaultSchemaRef.current = defaultSchema
  const selectionChangeRef = useRef(onSelectionChange)
  selectionChangeRef.current = onSelectionChange
  const trRef = useRef(tr)
  trRef.current = tr

  const [selBar, setSelBar] = useState<{ left: number; top: number; text: string; below: boolean } | null>(null)
  const [stats, setStats] = useState<EditorStats>(() => editorStats(code, 0))
  const [hoverCard, setHoverCard] = useState<HoverCardState | null>(null)
  const [hoverPos, setHoverPos] = useState<{ left: number; top: number }>({ left: 16, top: 8 })
  const [workerMeta, setWorkerMeta] = useState<{ mode: 'worker' | 'fallback'; ready: boolean; seq: number }>({
    mode: typeof Worker !== 'undefined' ? 'worker' : 'fallback',
    ready: false,
    seq: 0,
  })

  function preferencesExt(): Extension {
    if (plain) return keymap.of(completionKeymap.filter(binding => binding.key === 'Ctrl-Space'))
    return [
      EditorState.tabSize.of(preferences.tabWidth),
      indentUnit.of(' '.repeat(preferences.tabWidth)),
      ...(preferences.lineWrapping ? [EditorView.lineWrapping] : []),
      ...(preferences.foldGutter ? [foldGutter(), keymap.of(foldKeymap)] : []),
      Prec.high(
        keymap.of([
          {
            key: preferences.completionKey,
            run: view => !imeKey.current && !view.composing && !view.compositionStarted && startCompletion(view),
          },
        ]),
      ),
    ]
  }

  function langExt(): Extension {
    if (plain) {
      const exts: Extension[] = []
      if (completion) exts.push(autocompletion({ override: [completion] }))
      if (lintSource) exts.push(linter(view => lintSource(view)), lintGutter())
      return exts
    }
    const dialect = dialectFor(engine)
    const exts: Extension[] = [
      Prec.high(sqlEditorTheme),
      new LanguageSupport(
        dialect.language,
        dialect.language.data.of({ autocomplete: guardedSqlKeywordCompletion(dialect) }),
      ),
      autocompletion({ activateOnTyping: preferences.completionOnTyping }),
      EditorView.theme({
        '.cm-tooltip-autocomplete, .cm-tooltip-autocomplete > ul': { maxWidth: 'min(680px, calc(100vw - 32px))' },
        '.cm-tooltip-autocomplete > ul > li': { whiteSpace: 'normal', overflowWrap: 'anywhere' },
      }),
      ...(preferences.signatureHelp
        ? [sqlSignatureTooltip(engine, tr('dbviews.functionParameters'), tr('dbviews.functionSignatureHint'))]
        : []),
      foldService.of((state, lineStart, lineEnd) => {
        const ranges = state.field(analysisOverlayField, false)?.foldRanges ?? []
        const hit = ranges.find(r => r.from >= lineStart && r.from <= lineEnd && r.to > lineEnd)
        return hit ? { from: hit.from, to: hit.to } : null
      }),
    ]
    exts.push(dialect.language.data.of({ autocomplete: readySqlCompletion(sqlDataTypeCompletion(engine)) }))
    if (schema) {
      exts.push(
        dialect.language.data.of({
          autocomplete: readySqlCompletion(scopedSchemaCompletion(schema, defaultSchema, engine)),
        }),
      )
    }
    if (extraCompletion) {
      exts.push(dialect.language.data.of({ autocomplete: readySqlCompletion(extraCompletion) }))
    }
    // SQL diagnostics stay inline (no separate .cm-gutter-lint column; preserves SqlEditor.diagnostics.test.tsx).
    if (lintSource) {
      exts.push(
        linter(view => lintSource(view), { needsRefresh: update => update.selectionSet }),
        keymap.of(lintKeymap),
        EditorState.phrases.of({
          Diagnostics: tr('dbviews.sqlDiagnostics.panelTitle'),
          'No diagnostics': tr('dbviews.sqlDiagnostics.noIssues'),
        }),
      )
    }
    return exts
  }

  function resolveHoverInfo(tableRaw: string, schemaRaw?: string): SqlHoverTableInfo | null {
    const catalog = hoverCatalogRef.current
    if (!catalog) return null
    const lowerTable = tableRaw.toLowerCase()
    const lowerSchema = (schemaRaw || defaultSchemaRef.current || '').toLowerCase()
    const qualifiedKey = lowerSchema ? `${lowerSchema}.${lowerTable}` : ''
    if (qualifiedKey && catalog[qualifiedKey]) return catalog[qualifiedKey]
    if (catalog[lowerTable]) return catalog[lowerTable]
    for (const entry of Object.values(catalog)) {
      if (entry.table.toLowerCase() === lowerTable) return entry
    }
    return null
  }

  // Mount CodeMirror once.
  useEffect(() => {
    if (!hostRef.current) return
    const playGutter = gutter({
      class: 'cm-sql-play-gutter',
      lineMarker(view, line) {
        if (plainRef.current) return null
        const lineNo = view.state.doc.lineAt(line.from).number
        const stmts = view.state.field(analysisOverlayField, false)?.statements ?? []
        const match = stmts.find(s => s.startLine === lineNo)
        if (!match) return null
        return new StatementPlayMarker(
          match,
          trRef.current('sqlPro.gutterRunStatement', { index: match.index + 1 }),
          stmt => onRunStatementRef.current?.(stmt.sql, stmt),
        )
      },
      lineMarkerChange: update =>
        update.docChanged || update.transactions.some(t => t.effects.some(e => e.is(setAnalysisOverlay))),
    })

    const initialScan = !plainRef.current
      ? scanSqlDocument(code, false)
      : { statements: [], foldRanges: [], referencedTables: [], fastIssues: [] }
    const initialParams = !plainRef.current ? extractSqlParameters(code).occurrences : []
    latestStatementsRef.current = initialScan.statements

    const extensions: Extension[] = [
      analysisOverlayField.init(() => ({
        statements: initialScan.statements,
        parameters: initialParams,
        foldRanges: initialScan.foldRanges,
        referencedTables: initialScan.referencedTables,
        errorPosition: errorPosition ?? null,
      })),
      overlayDecorationsField,
      playGutter,
      lineNumbers(),
      highlightActiveLineGutter(),
      history(),
      search({ top: true }),
      searchUiCompartment.current.of(sqlSearchPhrases(tr)),
      EditorView.theme({
        '.cm-panels': { backgroundColor: 'var(--surface-subtle)', color: 'var(--text-primary)' },
        '.cm-search input': {
          backgroundColor: 'var(--surface-card)',
          color: 'var(--text-primary)',
          border: '1px solid var(--border-hairline)',
          borderRadius: '5px',
        },
        '.cm-search button': {
          backgroundImage: 'none',
          backgroundColor: 'var(--surface-sunken)',
          color: 'var(--text-primary)',
          border: '1px solid var(--border-hairline)',
          borderRadius: '5px',
        },
      }),
      bracketMatching(),
      closeBrackets(),
      indentOnInput(),
      syntaxHighlighting(catioHighlight),
      catioTheme,
      ...(placeholder ? [cmPlaceholder(placeholder)] : []),
      Prec.highest(
        EditorView.domEventHandlers({
          keydown: event => {
            imeKey.current = event.isComposing || event.keyCode === 229
            return false
          },
          mousedown: event => {
            const targetEl = event.target as HTMLElement | null
            if (!targetEl) return false
            const paramEl = targetEl.closest('.param-tok') as HTMLElement | null
            if (paramEl?.dataset.paramName && onParamClickRef.current) {
              event.preventDefault()
              onParamClickRef.current(paramEl.dataset.paramName)
              return true
            }
            if ((event.metaKey || event.ctrlKey) && onNavigateObjectRef.current) {
              const refEl = targetEl.closest('.cm-sql-ident-ref') as HTMLElement | null
              if (refEl?.dataset.identTable) {
                event.preventDefault()
                onNavigateObjectRef.current(refEl.dataset.identSchema || undefined, refEl.dataset.identTable)
                return true
              }
            }
            return false
          },
          mouseover: event => {
            if (plainRef.current) return false
            const targetEl = event.target as HTMLElement | null
            const refEl = targetEl?.closest('.cm-sql-ident-ref') as HTMLElement | null
            if (!refEl?.dataset.identTable) return false
            const info = resolveHoverInfo(refEl.dataset.identTable, refEl.dataset.identSchema)
            const rect = refEl.getBoundingClientRect()
            setHoverCard({
              table: info?.table ?? refEl.dataset.identTable,
              schema: info?.schema ?? (refEl.dataset.identSchema || defaultSchemaRef.current),
              columns: info?.columns ?? [],
              fks: info?.fks ?? [],
              rows: info?.rows,
              anchorRect: { left: rect.left, right: rect.right, top: rect.top, bottom: rect.bottom },
            })
            return false
          },
          mouseout: event => {
            const targetEl = event.target as HTMLElement | null
            const related = event.relatedTarget as HTMLElement | null
            if (targetEl?.closest('.cm-sql-ident-ref') && !related?.closest('#sql-hover-card') && !related?.closest('.cm-sql-ident-ref')) {
              setHoverCard(null)
            }
            return false
          },
        }),
      ),
      keymap.of([
        {
          key: 'Alt-Enter',
          run: view => {
            if (imeKey.current || view.composing || view.compositionStarted) return false
            const sel = view.state.selection.main
            if (!sel.empty && onRunSelectionRef.current) {
              const text = view.state.sliceDoc(sel.from, sel.to).trim()
              if (text) {
                onRunSelectionRef.current(text)
                setSelBar(null)
                return true
              }
              return true
            }
            onRunRef.current?.()
            setSelBar(null)
            return true
          },
        },
        {
          key: 'Alt-Shift-Enter',
          run: view => {
            if (imeKey.current || view.composing || view.compositionStarted) return false
            onRunAllRef.current?.()
            return true
          },
        },
        { key: 'Tab', run: view => !imeKey.current && !view.composing && !view.compositionStarted && acceptCompletion(view) },
        ...closeBracketsKeymap,
        ...completionKeymap.filter(binding => binding.key !== 'Ctrl-Space'),
        ...historyKeymap,
        ...searchKeymap,
        ...defaultKeymap,
        indentWithTab,
      ]),
      preferencesCompartment.current.of(preferencesExt()),
      sqlCompartment.current.of(langExt()),
      EditorView.updateListener.of(update => {
        if (update.docChanged) {
          onChangeRef.current(update.state.doc.toString())
        }
        if (update.selectionSet || update.docChanged) {
          setSelBar(null)
          const s = update.state
          const selection = s.selection.main
          selectionChangeRef.current?.(!selection.empty && !!s.sliceDoc(selection.from, selection.to).trim())
          targetChangeRef.current?.(sqlExecutionTarget(s, selection.empty ? 'current' : 'selection', !!plainRef.current))
          setStats(editorStats(s.doc.toString(), s.selection.main.head))
        }
      }),
    ]
    const view = new EditorView({
      state: EditorState.create({ doc: code, extensions }),
      parent: hostRef.current,
    })
    viewRef.current = view
    targetChangeRef.current?.(sqlExecutionTarget(view.state, 'current', !!plainRef.current))
    let ro: ResizeObserver | undefined
    if (typeof ResizeObserver !== 'undefined' && rootRef.current) {
      ro = new ResizeObserver(() => viewRef.current?.requestMeasure())
      ro.observe(rootRef.current)
    }
    return () => {
      ro?.disconnect()
      selectionChangeRef.current?.(false)
      targetChangeRef.current?.({ target: null, reason: 'notReady' })
      view.destroy()
      viewRef.current = null
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  // Dedicated 3-layer Web Worker lifecycle for SQL mode (terminated cleanly on unmount).
  useEffect(() => {
    if (plain) return
    const client = new SqlWorkerClient()
    workerClientRef.current = client
    return () => {
      client.dispose()
      if (workerClientRef.current === client) workerClientRef.current = null
    }
  }, [plain])

  // Dispatch async analysis to Web Worker whenever code, engine, or catalog schema changes.
  useEffect(() => {
    if (plain) return
    const client = workerClientRef.current
    if (!client) return
    let cancelled = false
    const timer = window.setTimeout(() => {
      void client.analyze(
        {
          sql: code,
          engine,
          schema: diagnosticSchema,
          checkReferences: preferences.referenceDiagnostics,
        },
        res => {
          if (cancelled) return
          latestStatementsRef.current = res.statements
          onAnalysisChangeRef.current?.(res)
          const status = client.getStatus()
          setWorkerMeta({ mode: status.mode, ready: true, seq: res.seq })
          viewRef.current?.dispatch({
            effects: setAnalysisOverlay.of({
              statements: res.statements,
              parameters: res.parameters,
              foldRanges: res.foldRanges,
              referencedTables: res.referencedTables,
            }),
          })
        },
      )
    }, workerMeta.ready ? 60 : 0)
    return () => {
      cancelled = true
      window.clearTimeout(timer)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [code, engine, diagnosticSchema, plain, preferences.referenceDiagnostics])

  // Sync server error position highlight into CodeMirror decoration field.
  useEffect(() => {
    viewRef.current?.dispatch({
      effects: setAnalysisOverlay.of({ errorPosition: errorPosition ?? null }),
    })
  }, [errorPosition])

  // Recompute anti-clipping Hover Card position whenever hoverCard changes.
  useLayoutEffect(() => {
    if (!hoverCard || !rootRef.current || !hoverCardRef.current) return
    const rootRect = rootRef.current.getBoundingClientRect()
    const cardW = hoverCardRef.current.offsetWidth || 268
    const cardH = hoverCardRef.current.offsetHeight || 76
    const relLeft = hoverCard.anchorRect.left - rootRect.left
    const relRight = hoverCard.anchorRect.right - rootRect.left
    const relTop = hoverCard.anchorRect.top - rootRect.top
    const relBottom = hoverCard.anchorRect.bottom - rootRect.top

    // Prefer placing ABOVE the hovered token; flip cleanly when on first line (near top edge)
    const aboveTop = relTop - cardH - 6
    const belowTop = relBottom + 6
    let top: number
    let left: number

    if (aboveTop >= 6 && rootRect.top + aboveTop >= 6) {
      top = aboveTop
      left = relLeft
    } else if (belowTop + cardH <= rootRect.height - 6 && rootRect.top + belowTop + cardH <= window.innerHeight - 6) {
      top = belowTop
      left = relLeft
    } else {
      top = Math.max(6, Math.min(relTop - 4, rootRect.height - cardH - 6))
      left = relRight + 10
    }

    // Clamp horizontally and vertically inside BOTH editor container and viewport
    const maxLeftContainer = Math.max(8, rootRect.width - cardW - 8)
    const maxLeftViewport = Math.max(8, window.innerWidth - rootRect.left - cardW - 8)
    left = Math.max(8, Math.min(left, maxLeftContainer, maxLeftViewport))

    const maxTopContainer = Math.max(6, rootRect.height - cardH - 6)
    const maxTopViewport = Math.max(6, window.innerHeight - rootRect.top - cardH - 6)
    top = Math.max(6, Math.min(top, maxTopContainer, maxTopViewport))

    setHoverPos({ left, top })
  }, [hoverCard])

  // Reconfigure the language/completion extension when schema, plain mode, or completion changes.
  useEffect(() => {
    const view = viewRef.current
    if (!view) return
    view.dispatch({ effects: sqlCompartment.current.reconfigure(langExt()) })
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [schema, engine, defaultSchema, plain, completion, lintSource, extraCompletion, tr, preferences.completionOnTyping, preferences.signatureHelp])

  useEffect(() => {
    viewRef.current?.dispatch({ effects: preferencesCompartment.current.reconfigure(preferencesExt()) })
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [preferences, plain])

  useEffect(() => {
    const view = viewRef.current
    if (!view) return
    const wasOpen = searchPanelOpen(view.state)
    if (wasOpen) closeSearchPanel(view)
    view.dispatch({ effects: searchUiCompartment.current.reconfigure(sqlSearchPhrases(tr)) })
    if (wasOpen) openSearchPanel(view)
  }, [tr])

  // Sync external `code` changes into CodeMirror without clobbering local cursor.
  useEffect(() => {
    const view = viewRef.current
    if (!view) return
    const current = view.state.doc.toString()
    if (current === code) return
    view.dispatch({ changes: { from: 0, to: current.length, insert: code } })
  }, [code])

  useImperativeHandle(
    ref,
    () => ({
      insertAtCursor(text: string, newLine?: boolean) {
        const view = viewRef.current
        if (!view) return code
        if (newLine) {
          const docLen = view.state.doc.length
          const endsWithNl = docLen > 0 && view.state.doc.sliceString(docLen - 1) === '\n'
          const insert = (docLen > 0 && !endsWithNl ? '\n' : '') + text
          view.dispatch({
            changes: { from: docLen, insert },
            selection: { anchor: docLen + insert.length },
          })
          const next = view.state.doc.toString()
          onChangeRef.current(next)
          try {
            view.focus()
          } catch {
            /* best-effort */
          }
          return next
        }
        view.dispatch(view.state.replaceSelection(text))
        const next = view.state.doc.toString()
        onChangeRef.current(next)
        try {
          view.focus()
        } catch {
          /* best-effort */
        }
        return next
      },
      openSearch() {
        const view = viewRef.current
        if (view) openSearchPanel(view)
      },
      getExecutionTarget(scope) {
        const view = viewRef.current
        return view ? sqlExecutionTarget(view.state, scope, !!plainRef.current) : { target: null, reason: 'notReady' }
      },
      selectRange(from, to) {
        const view = viewRef.current
        if (!view || from < 0 || to < from || to > view.state.doc.length) return
        view.dispatch({ selection: { anchor: from, head: to }, scrollIntoView: true })
        view.focus()
      },
      getSelectedText() {
        const view = viewRef.current
        if (!view) return ''
        const sel = view.state.selection.main
        if (sel.empty) return ''
        const text = view.state.sliceDoc(sel.from, sel.to)
        return text.trim() ? text : ''
      },
      getCursorOffset() {
        return viewRef.current?.state.selection.main.head ?? 0
      },
      getStatements() {
        return latestStatementsRef.current
      },
      jumpToPosition(line: number, column: number) {
        const view = viewRef.current
        if (!view) return
        const safeLine = Math.min(Math.max(1, line), view.state.doc.lines)
        const lineObj = view.state.doc.line(safeLine)
        const pos = Math.min(lineObj.from + Math.max(0, column - 1), lineObj.to)
        view.dispatch({ selection: { anchor: pos }, scrollIntoView: true })
        try {
          view.focus()
        } catch {
          /* best-effort */
        }
      },
    }),
    [code],
  )

  function onMouseUp(e: React.MouseEvent<HTMLDivElement>) {
    const view = viewRef.current
    const root = rootRef.current
    if (!view || !root) return
    const sel = view.state.selection.main
    if (sel.empty) {
      setSelBar(null)
      return
    }
    const text = view.state.sliceDoc(sel.from, sel.to)
    if (!text || !text.trim()) {
      setSelBar(null)
      return
    }
    const rootRect = root.getBoundingClientRect()
    const scale = rootRect.width / root.offsetWidth || 1
    const rawLeft = (e.clientX - rootRect.left) / scale
    const top = (e.clientY - rootRect.top) / scale
    const below = top < 48
    const left = Math.max(86, Math.min(rawLeft, root.offsetWidth - 86))
    setSelBar({ left, top, text: text.trim(), below })
  }
  function runSel() {
    if (selBar) onRunSelection?.(selBar.text)
    setSelBar(null)
  }
  function copySel() {
    if (selBar && navigator.clipboard) navigator.clipboard.writeText(selBar.text).catch(() => {})
    setSelBar(null)
  }
  function askSelAI() {
    if (selBar) window.dispatchEvent(new CustomEvent('catio-ask-ai', { detail: { text: selBar.text, target, kind: 'sql' } }))
    setSelBar(null)
  }

  return (
    <MetadataNodeActions
      items={contextActions ?? []}
      showTrigger={false}
      ownerKey={contextKey ?? target}
      title={tr('dbviews.moreActions')}
      style={{ height: '100%', minHeight: 0 }}
    >
      <div
        ref={rootRef}
        className="col"
        data-sql-worker-mode={workerMeta.mode}
        data-sql-worker-ready={workerMeta.ready ? 'true' : 'false'}
        data-sql-worker-seq={String(workerMeta.seq)}
        onMouseLeave={() => setHoverCard(null)}
        style={{
          position: 'relative',
          background: 'var(--surface-subtle)',
          minHeight: minHeight || 0,
          height: '100%',
          width: '100%',
          overflow: 'hidden',
        }}
      >
        <div
          ref={hostRef}
          onMouseUp={onMouseUp}
          onMouseDown={() => {
            setSelBar(null)
            setHoverCard(null)
          }}
          style={{ flex: 1, minHeight: 0, width: '100%', overflow: 'hidden' }}
        />

        {/* Upward anti-clipping Hover Card for referenced tables/views */}
        {hoverCard && (
          <div
            ref={hoverCardRef}
            id="sql-hover-card"
            data-testid="sql-hover-card"
            className="sql-hover"
            onMouseLeave={() => setHoverCard(null)}
            style={{
              left: hoverPos.left,
              top: hoverPos.top,
            }}
          >
            <div className="row gap6" style={{ alignItems: 'center', marginBottom: 4 }}>
              <Icon name="table-2" size={13} style={{ color: 'var(--accent-primary)', flex: 'none' }} />
              <strong className="mono" style={{ color: 'var(--text-primary)' }}>
                {hoverCard.schema ? `${hoverCard.schema}.${hoverCard.table}` : hoverCard.table}
              </strong>
              {onNavigateObject && (
                <button
                  type="button"
                  className="btn btn-ghost sm"
                  style={{ marginLeft: 'auto', height: 20, padding: '0 6px', fontSize: 10.5 }}
                  onClick={() => {
                    onNavigateObject(hoverCard.schema, hoverCard.table)
                    setHoverCard(null)
                  }}
                >
                  {tr('sqlPro.hoverOpenTable')}
                </button>
              )}
            </div>
            <div style={{ color: 'var(--text-tertiary)', fontSize: 11, lineHeight: 1.5 }}>
              {hoverCard.columns.length > 0
                ? `${hoverCard.columns.length} ${tr('dbviews.workspace.columns')}${hoverCard.rows ? ` · ${hoverCard.rows}` : ''}`
                : tr('sqlPro.hoverCmdClickHint')}
            </div>
            {hoverCard.columns.length > 0 && (
              <div
                className="mono"
                style={{
                  marginTop: 5,
                  fontSize: 10.5,
                  color: 'var(--text-secondary)',
                  whiteSpace: 'nowrap',
                  overflow: 'hidden',
                  textOverflow: 'ellipsis',
                }}
              >
                {hoverCard.columns.slice(0, 6).join(', ')}
                {hoverCard.columns.length > 6 ? ` +${hoverCard.columns.length - 6}` : ''}
              </div>
            )}
            {hoverCard.fks.length > 0 && (
              <div className="mono" style={{ marginTop: 4, fontSize: 10.5, color: 'var(--text-tertiary)' }}>
                {hoverCard.fks.slice(0, 2).join(' · ')}
              </div>
            )}
          </div>
        )}

        {/* selection toolbar — copy / ask AI / run */}
        {selBar && (
          <div
            className="row gap2 pop-in"
            style={{
              position: 'absolute',
              left: selBar.left,
              top: selBar.below ? selBar.top + 18 : selBar.top - 10,
              transform: selBar.below ? 'translate(-50%, 0)' : 'translate(-50%, -100%)',
              zIndex: 30,
              background: 'var(--surface-elevated)',
              border: '1px solid var(--border-hairline-alt)',
              borderRadius: 9,
              boxShadow: 'var(--shadow-dropdown)',
              padding: 3,
            }}
          >
            <button
              className="row gap5 sel-pill"
              onMouseDown={e => e.preventDefault()}
              onClick={copySel}
              style={{ height: 27, padding: '0 10px', borderRadius: 7, fontSize: 12, fontWeight: 600, color: 'var(--text-secondary)' }}
            >
              <Icon name="copy" size={13} /> {tr('dbviews.copySel')}
            </button>
            <div style={{ width: 1, background: 'var(--border-hairline)', margin: '3px 1px' }} />
            <button
              className="row gap5 sel-pill"
              onMouseDown={e => e.preventDefault()}
              onClick={askSelAI}
              style={{ height: 27, padding: '0 10px', borderRadius: 7, fontSize: 12, fontWeight: 600, color: 'var(--accent-primary)' }}
            >
              <Icon name="wand" size={13} /> {tr('dbviews.askAI')}
            </button>
            {onRunSelection && (
              <>
                <div style={{ width: 1, background: 'var(--border-hairline)', margin: '3px 1px' }} />
                <button
                  className="row gap5 sel-pill"
                  onMouseDown={e => e.preventDefault()}
                  onClick={runSel}
                  style={{ height: 27, padding: '0 10px', borderRadius: 7, fontSize: 12, fontWeight: 600, color: 'var(--signal-green)' }}
                >
                  <Icon name="play" size={13} /> {tr('dbviews.runSelection')}
                </button>
              </>
            )}
            <span
              style={{
                position: 'absolute',
                left: '50%',
                ...(selBar.below ? { top: -5 } : { bottom: -5 }),
                transform: 'translateX(-50%) rotate(45deg)',
                width: 8,
                height: 8,
                background: 'var(--surface-elevated)',
                borderRight: '1px solid var(--border-hairline-alt)',
                borderBottom: '1px solid var(--border-hairline-alt)',
              }}
            />
          </div>
        )}

        {/* status bar — caret line:col · line count · char count */}
        <div
          className="row"
          style={{
            flex: 'none',
            justifyContent: 'flex-end',
            padding: '3px 12px',
            borderTop: '1px solid var(--border-hairline)',
            background: 'var(--surface-subtle)',
            fontSize: 11,
            color: 'var(--text-faint)',
            fontFamily: "'Geist Mono', monospace",
            userSelect: 'none',
          }}
        >
          {tr('dbviews.editorStats', { line: stats.line, col: stats.col, lines: stats.lines, chars: stats.chars })}
        </div>
      </div>
    </MetadataNodeActions>
  )
})
