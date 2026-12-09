/* eslint-disable react-refresh/only-export-components */
import { useState, useEffect, useRef, useMemo, useCallback, lazy, Suspense } from 'react'
import { type ReactCodeMirrorRef } from '@uiw/react-codemirror'
import type { Tab, QueryResult, ColumnInfo, DataTabState, ScriptQueryResult, ScriptQueryValidationResult, SequentialScriptResult, ExportOverrideData, RowKeyInfo } from '../../types'
import { api } from '../../api/client'
import { showToast } from '../../utils/toast'
import { useSchemaStore } from '../../store/schemaStore'
import { useQueryLogStore } from '../../store/queryLogStore'
import { useTabStore } from '../../store/tabStore'
import { useSessionStore } from '../../store/sessionStore'
import QueryEditor from './QueryEditor'
import type { DuplicateRowMode, InsertDraftAnchor, ResultGridHandle } from './ResultGrid'
import { buildResultGridRowId } from '../../utils/rowIdentity'
import { formatRowCount } from '../../utils/formatRows'
import ResultToolbar from './ResultToolbar'
import FilterHistoryDropdown from './FilterHistoryDropdown'
import { Download, Upload, Search, Filter, X, Eye, WrapText, ArrowUpDown, Plus, Trash2, Check, PencilLine, Undo2 } from 'lucide-react'
import Button from '../ui/Button'
import LimitSelect from '../ui/LimitSelect'
import RefreshIcon from '../ui/RefreshIcon'
import Progress from '../ui/Progress'
import Tooltip from '../ui/Tooltip'
import { LoadingState } from '../ui/Spinner'
import Modal from '../ui/Modal'
import ConfirmDialog from '../ui/ConfirmDialog'
import ReactCodeMirror from '@uiw/react-codemirror'
import { sql, MySQL } from '@codemirror/lang-sql'
import { oneDark } from '@codemirror/theme-one-dark'
import { EditorView, keymap, tooltips } from '@codemirror/view'
import { Prec, type Extension } from '@codemirror/state'
import type { CompletionContext, CompletionResult } from '@codemirror/autocomplete'
import { LIMIT_OPTIONS, SQL_KW, MYSQL_BUILTIN_OPTIONS } from '../../constants/sql'
import { isMac } from '../../utils/platform'
import { loadFilterHistory, recordFilterHistory } from '../../utils/filterHistory'
import { AnimatePresence, useReducedMotion } from 'motion/react'
import * as m from 'motion/react-m'
import { exitTransition, motionDistance, motionDuration, motionEase, surfaceTransition } from '../../motion/tokens'
import { useHandoff } from '../../motion/useHandoff'
import useEverOpened from '../../hooks/useEverOpened'
import TransitionVeil from '../ui/TransitionVeil'
import Label from '../ui/Label'
import { isImeComposing } from '../../utils/keyboard'
import { randomId } from '../../utils/randomId'

const TableSchemaView = lazy(() => import('../table/TableSchemaView'))
const loadResultGrid = () => import('./ResultGrid')
const ResultGrid = lazy(loadResultGrid)
const ExportDialog = lazy(() => import('../table/ExportDialog'))
const ImportDialog = lazy(() => import('../table/ImportDialog'))
const BulkConfirmDialog = lazy(() => import('./BulkConfirmDialog'))
const BulkResultSummary = lazy(() => import('./BulkResultSummary'))


const KEY_WORD_WRAP = 'lagun-query-word-wrap'
const KEY_FILTER_WORD_WRAP = 'lagun-data-filter-word-wrap'
const KEY_EDITOR_HEIGHT = 'lagun-query-editor-height'
const configuredFastExecuteThreshold = Number(import.meta.env.VITE_LAGUN_BULK_WRITE_THRESHOLD ?? 25)
const FAST_EXECUTE_THRESHOLD = Number.isFinite(configuredFastExecuteThreshold) && configuredFastExecuteThreshold > 0
  ? Math.floor(configuredFastExecuteThreshold)
  : 25
const SEQUENTIAL_EXECUTE_TOKENS: Record<string, true> = {
  SET: true,
  USE: true,
  CALL: true,
  DELIMITER: true,
}
const FAST_EXECUTE_TOKENS: Record<string, true> = { INSERT: true, UPDATE: true, DELETE: true }

interface ExecutedQueryResult {
  id: string
  result: QueryResult
  sql: string
  scriptResult?: ScriptQueryResult
}

interface QueryExportContext {
  sql: string
  rowsOverride?: ExportOverrideData
}

try {
  const oldWrap = localStorage.getItem('queryWordWrap')
  if (oldWrap !== null && localStorage.getItem(KEY_WORD_WRAP) === null) {
    localStorage.setItem(KEY_WORD_WRAP, oldWrap)
    localStorage.removeItem('queryWordWrap')
  }
  const oldHeight = localStorage.getItem('queryEditorHeight')
  if (oldHeight !== null && localStorage.getItem(KEY_EDITOR_HEIGHT) === null) {
    localStorage.setItem(KEY_EDITOR_HEIGHT, oldHeight)
    localStorage.removeItem('queryEditorHeight')
  }
} catch { /* localStorage unavailable (private browsing, etc.) */ }

interface Props {
  tab: Tab
  active?: boolean
}

export default function TabContent({ tab, active = true }: Props) {
  if (tab.type === 'query') {
    return <QueryTab tab={tab} />
  }
  return <TableTab tab={tab} active={active} />
}

export function splitStatements(sql: string): string[] {
  const statements: string[] = []
  let current = ''
  let delimiter = ';'
  let inSingle = false, inDouble = false, inBacktick = false
  let inLineComment = false, inBlockComment = false

  for (let i = 0; i < sql.length; i++) {
    const ch = sql[i], next = sql[i + 1]
    // A DELIMITER command is only recognised between statements, the same way
    // the backend's streaming splitter handles procedure bodies. Checking the
    // first letter first avoids slicing the rest of a large script per char.
    if ((ch === 'D' || ch === 'd') && !inSingle && !inDouble && !inBacktick && !inLineComment && !inBlockComment && current.trim() === '') {
      const directive = /^[ \t]*DELIMITER[ \t]+(\S+)[^\S\n]*(?:\r?\n|$)/i.exec(sql.slice(i))
      if (directive) {
        delimiter = directive[1]
        i += directive[0].length - 1
        continue
      }
    }
    if (inLineComment) { current += ch; if (ch === '\n') inLineComment = false; continue }
    if (inBlockComment) {
      if (ch === '*' && next === '/') { current += '*/'; i++; inBlockComment = false }
      else current += ch
      continue
    }
    if (inSingle || inDouble || inBacktick) {
      const quote = inSingle ? "'" : inDouble ? '"' : '`'
      current += ch
      if (ch === '\\' && !inBacktick && next !== undefined) { current += next; i++ }
      else if (ch === quote && next === quote) { current += next; i++ }
      else if (ch === quote) inSingle = inDouble = inBacktick = false
      continue
    }
    if (ch === '#' || (ch === '-' && next === '-' && /\s/.test(sql[i + 2] ?? ''))) {
      inLineComment = true
      current += ch
      continue
    }
    if (ch === '/' && next === '*') { inBlockComment = true; current += '/*'; i++; continue }
    if (ch === "'") { inSingle = true; current += ch; continue }
    if (ch === '"') { inDouble = true; current += ch; continue }
    if (ch === '`') { inBacktick = true; current += ch; continue }
    if (delimiter !== '' && sql.startsWith(delimiter, i)) {
      const t = current.trim()
      if (t) statements.push(t)
      current = ''
      i += delimiter.length - 1
      continue
    }
    current += ch
  }
  const t = current.trim()
  if (t) statements.push(t)
  return statements
}

export function formatScriptError(error: ScriptQueryResult['error'] | ScriptQueryValidationResult['error']): string {
  if (!error) return 'Large write script failed'
  return `${error.problem}\n${error.cause}\n${error.fix}`
}

function statementFirstToken(statement: string): string {
  const stripped = statement.replace(
    /^(?:\s+|--(?=\s)[^\n]*(?:\n|$)|#[^\n]*(?:\n|$)|\/\*(?!!)[\s\S]*?\*\/)*/,
    '',
  )
  return stripped.match(/^[A-Za-z]+/)?.[0].toUpperCase() ?? ''
}

/**
 * Whether a validated script needs the confirmation dialog before it runs.
 *
 * `run()` uses this instead of reading the `bulkConfirm` state in its `finally`
 * block: that state is set asynchronously, so the value captured by the closure
 * was always falsy and the results the dialog was about to show got wiped.
 */
export function needsBulkConfirmation(validation: ScriptQueryValidationResult): boolean {
  const counts = validation.operation_counts ?? {}
  return (counts.UPDATE ?? 0) > 0 || (counts.DELETE ?? 0) > 0
}

export function shouldTryFastExecute(statements: string[]): boolean {
  if (statements.length < FAST_EXECUTE_THRESHOLD) return false
  for (const statement of statements) {
    if (!FAST_EXECUTE_TOKENS[statementFirstToken(statement)]) return false
  }
  return true
}

export function shouldUseSequentialExecute(statements: string[]): boolean {
  if (statements.length > 1) return true
  return statements.some(statement => {
    const token = statementFirstToken(statement)
    // Executable MySQL comments must reach the delimiter-aware script parser.
    return !token || Boolean(SEQUENTIAL_EXECUTE_TOKENS[token])
  })
}

// Statements that add, remove, or rename a table (or its indexes) leave the
// schema tree's cached table list stale: nothing else re-fetches it after a
// statement typed directly into the editor, unlike row edits made through the
// grid, which already invalidate that cache themselves.
const SCHEMA_CHANGING_TOKENS = new Set(['CREATE', 'ALTER', 'DROP', 'RENAME', 'TRUNCATE'])

export function statementsChangeSchema(statements: string[]): boolean {
  return statements.some(stmt => SCHEMA_CHANGING_TOKENS.has(statementFirstToken(stmt)))
}

export function scriptResultToQueryResult(result: ScriptQueryResult): QueryResult {
  const rows: unknown[][] = [
    ['Statements executed', result.statements_executed],
    ['Affected rows', result.affected_rows],
    ['Elapsed', `${result.exec_time_ms} ms`],
    ['Transaction', result.error?.code === 'CANCELLED_ROLLED_BACK' ? 'Cancelled' : result.rolled_back ? 'Rolled back' : result.ok ? 'Committed' : 'Not committed'],
  ]
  if (result.failed_statement_index !== null && result.failed_statement_index !== undefined) {
    rows.push(['Failed statement', result.failed_statement_index + 1])
  }
  if (result.failed_statement_preview) rows.push(['Failed preview', result.failed_statement_preview])

  return {
    columns: ['Field', 'Value'],
    rows,
    row_count: rows.length,
    affected_rows: result.affected_rows,
    exec_time_ms: result.exec_time_ms,
    error: result.error ? formatScriptError(result.error) : undefined,
  }
}

export const shouldKeepPreviousResultOnLoad = (nextResult: QueryResult, currentResult: QueryResult | null): boolean => {
  return Boolean(nextResult.error && currentResult !== null)
}

export const normalizeDataTabState = (state?: DataTabState): Required<DataTabState> => {
  return {
    view: state?.view ?? 'schema',
    globalSearch: state?.globalSearch ?? '',
    whereFilter: state?.whereFilter ?? '',
    appliedWhere: state?.appliedWhere ?? '',
    showFilterBar: state?.showFilterBar ?? Boolean(state?.whereFilter || state?.appliedWhere),
    limit: state?.limit ?? 1000,
  }
}

export const shouldDebounceDataSearch = (
  previousSearch: string,
  nextSearch: string,
  view: 'schema' | 'data',
) => view === 'data' && previousSearch !== nextSearch

export const buildQueryResultExportData = (
  result: QueryResult | undefined,
  grid: Pick<ResultGridHandle, 'isAnyFilterPresent' | 'getFilteredData'> | null,
): ExportOverrideData | undefined => {
  if (!result) return undefined
  if (grid?.isAnyFilterPresent()) {
    return grid.getFilteredData()
  }
  return { columns: result.columns, rows: result.rows }
}

export const buildQueryExportContext = (
  entry: ExecutedQueryResult | undefined,
  grid: Pick<ResultGridHandle, 'isAnyFilterPresent' | 'getFilteredData'> | null,
): QueryExportContext | null => {
  if (!entry) return null
  return {
    sql: entry.sql,
    rowsOverride: buildQueryResultExportData(entry.result, grid),
  }
}

export const buildTableDataExportData = (
  result: QueryResult | null,
  grid: Pick<ResultGridHandle, 'getFilteredData'> | null,
  columnInfos?: ColumnInfo[],
): ExportOverrideData | undefined => {
  if (!result || result.error) return undefined
  if (grid) return grid.getFilteredData()
  const autoIncrementColumns = (columnInfos ?? []).filter(c => c.is_auto_increment).map(c => c.name)
  return autoIncrementColumns.length > 0
    ? { columns: result.columns, rows: result.rows, autoIncrementColumns }
    : { columns: result.columns, rows: result.rows }
}

export const buildSelectedRowsExportData = (
  result: QueryResult | null,
  rows: Record<string, unknown>[],
  columnInfos?: ColumnInfo[],
): ExportOverrideData | undefined => {
  if (!result || result.error || rows.length === 0) return undefined
  const autoIncrementColumns = (columnInfos ?? []).filter(c => c.is_auto_increment).map(c => c.name)
  return autoIncrementColumns.length > 0
    ? {
        columns: result.columns,
        rows: rows.map(row => result.columns.map(col => row[col] ?? null)),
        autoIncrementColumns,
      }
    : {
        columns: result.columns,
        rows: rows.map(row => result.columns.map(col => row[col] ?? null)),
      }
}

/** True while a dialog opened through `#lagun-overlays` is mounted. */
export function isOverlayDialogOpen(): boolean {
  return document.querySelector('#lagun-overlays [role="dialog"], #lagun-overlays [role="alertdialog"]') !== null
}

function quoteDataTabIdent(identifier: string): string {
  return `\`${identifier.replace(/`/g, '``')}\``
}

const NUMERIC_DATA_TYPES = new Set([
  'tinyint',
  'smallint',
  'mediumint',
  'int',
  'integer',
  'bigint',
  'decimal',
  'numeric',
  'float',
  'double',
  'real',
  'bit',
])

export function normalizeTableCellValue(
  column: ColumnInfo | undefined,
  value: unknown,
): { value: unknown; error: string | null } {
  const isEmptyNumeric = column
    && NUMERIC_DATA_TYPES.has(column.data_type.toLowerCase())
    && typeof value === 'string'
    && value.trim() === ''
  if (!isEmptyNumeric) return { value, error: null }
  if (column.is_nullable) return { value: null, error: null }
  return {
    value,
    error: `${column.name} cannot be empty. Enter a numeric value.`,
  }
}

export const buildTableDataSelectSql = (
  database: string,
  table: string,
  columns: ColumnInfo[],
  globalSearch: string,
  whereFilter: string,
): string => {
  let selectSql = `SELECT * FROM ${quoteDataTabIdent(database)}.${quoteDataTabIdent(table)}`
  const conditions: string[] = []

  if (globalSearch.trim() && columns.length > 0) {
    const escaped = globalSearch.replace(/\\/g, '\\\\').replace(/'/g, "''").replace(/%/g, '\\%').replace(/_/g, '\\_')
    const likeParts = columns.map(c => `${quoteDataTabIdent(c.name)} LIKE '%${escaped}%'`)
    conditions.push(`(${likeParts.join(' OR ')})`)
  }

  if (whereFilter.trim()) {
    conditions.push(`(${whereFilter.trim()})`)
  }

  if (conditions.length > 0) {
    selectSql += ` WHERE ${conditions.join(' AND ')}`
  }

  const orderColumns = columns.filter(c => c.is_primary_key).map(c => c.name)
  if (orderColumns.length > 0) {
    selectSql += ` ORDER BY ${orderColumns.map(quoteDataTabIdent).join(', ')}`
  }

  return selectSql
}

export const buildDuplicateRowDraftValues = (
  row: Record<string, unknown>,
  columns: ColumnInfo[],
  mode: DuplicateRowMode,
): Record<string, unknown> => {
  const values: Record<string, unknown> = {}
  columns.forEach(col => {
    if (mode === 'withoutKeys' && (col.is_primary_key || col.is_auto_increment)) return
    values[col.name] = row[col.name] ?? null
  })
  return values
}

export const buildEmptyRowDraftValues = (columns: ColumnInfo[]): Record<string, unknown> => {
  const values: Record<string, unknown> = {}
  columns.forEach(col => {
    if (col.is_auto_increment || col.column_default !== null) return
    if (col.is_nullable) values[col.name] = null
  })
  return values
}

/** Row-id set for the rows a delete/update request just committed. */
const deletedRowKeys = (
  rows: Record<string, unknown>[],
  rowKeyColumns: string[],
): Set<string> => new Set(
  rows.map(row => rowKeyColumns.map(pk => String(row[pk])).join('\x00')),
)

/**
 * Optimistic local removal of `deletedRows` from a result set, mirroring what
 * `DELETE` did server-side. Rows are matched by their key columns, which are
 * rendered as a `\x00`-joined string on both sides.
 */
export function filterDeletedRows(
  result: QueryResult | null,
  deletedRows: Record<string, unknown>[],
  rowKeyColumns: string[],
): QueryResult | null {
  if (!result) return result
  const deletedKeys = deletedRowKeys(deletedRows, rowKeyColumns)
  const newRows = result.rows.filter(row => {
    const key = rowKeyColumns.map(pk => String(row[result.columns.indexOf(pk)])).join('\x00')
    return !deletedKeys.has(key)
  })
  return { ...result, rows: newRows, row_count: newRows.length }
}

/**
 * Optimistic local application of committed cell edits, mirroring what
 * `UPDATE` did server-side. `pendingChanges` is keyed by the grid row id
 * (`buildResultGridRowId`) exactly as the grid reports it.
 */
export function applyEditsToRows(
  result: QueryResult | null,
  pendingChanges: Map<string, { changes: Record<string, unknown> }>,
  rowKeyColumns: string[],
  primaryKeyColumns: string[],
): QueryResult | null {
  if (!result) return result
  const keyCols = rowKeyColumns.length > 0 ? rowKeyColumns : result.columns
  const newRows = result.rows.map((row, rowIdx) => {
    const rowObj: Record<string, unknown> = {}
    result.columns.forEach((col, colIdx) => { rowObj[col] = row[colIdx] })
    const rowId = buildResultGridRowId(rowObj, rowIdx, keyCols, primaryKeyColumns.length === 0)
    const edit = pendingChanges.get(rowId)
    if (!edit) return row
    const updatedRow = [...row]
    for (const [col, newValue] of Object.entries(edit.changes)) {
      const colIndex = result.columns.indexOf(col)
      if (colIndex >= 0) updatedRow[colIndex] = newValue
    }
    return updatedRow
  })
  return { ...result, rows: newRows }
}

const MIN_EDITOR_HEIGHT = 100
const MAX_EDITOR_HEIGHT_FRACTION = 0.7

/** Promote a view panel for the duration of its opacity transition only.
    `lagun-view-panel` surfaces stay mounted for the life of a tab, so leaving
    `will-change` on them (see index.css) would keep a composited layer alive
    for every panel of every tab even while idle. Safari can drop the animation
    of a panel that was just switched in, so the promotion is added when the
    opacity transition starts and removed when it settles. */
function markPanelAnimating(node: HTMLElement | null, animating: boolean) {
  node?.classList.toggle('is-animating', animating)
}

interface DataExportContext {
  rowsOverride?: ExportOverrideData
  rowsOverrideLabel?: string
}

function QueryTab({ tab }: Props) {
  const storeSql = useTabStore(s => s.tabs.find(t => t.id === tab.id)?.sql ?? '')
  const setSqlStore = useTabStore(s => s.setSql)
  const setTabDirty = useTabStore(s => s.setTabDirty)
  const [sql, setSql] = useState(storeSql)
  const sqlRef = useRef(sql)
  sqlRef.current = sql

  // Debounce sync to store (and thus localStorage) — 500ms
  useEffect(() => {
    const timer = setTimeout(() => {
      setSqlStore(tab.id, sql)
      setTabDirty(tab.id, Boolean(sql.trim()))
    }, 500)
    return () => clearTimeout(timer)
  }, [sql, tab.id, setSqlStore, setTabDirty])

  // Flush on unmount so switching tabs doesn't lose the latest keystroke
  useEffect(() => {
    return () => {
      setSqlStore(tab.id, sqlRef.current)
      setTabDirty(tab.id, Boolean(sqlRef.current.trim()))
    }
  }, [tab.id, setSqlStore, setTabDirty])

  // Re-initialize local state when switching to a different tab's content
  // storeSql intentionally omitted — adding it would overwrite local edits on every debounce sync
  useEffect(() => { setSql(storeSql) }, [tab.id]) // eslint-disable-line react-hooks/exhaustive-deps

  const [results, setResults] = useState<ExecutedQueryResult[]>([])
  const [resultIdx, setResultIdx] = useState(0)
  const [running, setRunning] = useState(false)
  const [bulkConfirm, setBulkConfirm] = useState<{ validation: ScriptQueryValidationResult; sql: string; toRun: string } | null>(null)
  const [bulkStatements, setBulkStatements] = useState<string[]>([])
  const [bulkValidation, setBulkValidation] = useState<ScriptQueryValidationResult | null>(null)
  const [bulkCancelled, setBulkCancelled] = useState(false)
  const [limit, setLimit] = useState(1000)
  const [functions, setFunctions] = useState<string[]>([])
  const [queryExportContext, setQueryExportContext] = useState<QueryExportContext | null>(null)
  // Gate the lazily loaded dialogs' mount on "opened at least once": they are
  // kept mounted while closed for their exit animation, so an unconditional
  // render would fetch their chunks on every tab render.
  const bulkConfirmEverOpened = useEverOpened(bulkConfirm !== null)
  const queryExportEverOpened = useEverOpened(queryExportContext !== null && !!tab.database)
  const [resultSortActive, setResultSortActive] = useState(false)
  const abortControllerRef = useRef<AbortController | null>(null)
  const activeScriptExecutionRef = useRef<string | null>(null)
  const cancellingRef = useRef(false)
  const [editorHeight, setEditorHeight] = useState(() => {
    const saved = localStorage.getItem(KEY_EDITOR_HEIGHT)
    return saved ? Number(saved) : 192
  })
  const [wordWrap, setWordWrap] = useState(() => {
    const saved = localStorage.getItem(KEY_WORD_WRAP)
    return saved !== null ? saved === 'true' : true
  })
  const editorContainerRef = useRef<HTMLDivElement>(null)
  const gridRef = useRef<ResultGridHandle>(null)
  const editorRef = useRef<ReactCodeMirrorRef>(null)
  const tables = useSchemaStore(s => s.tables)
  const columns = useSchemaStore(s => s.columns)
  const databases = useSchemaStore(s => s.databases)
  const loadDatabases = useSchemaStore(s => s.loadDatabases)
  const loadTables = useSchemaStore(s => s.loadTables)
  const loadColumns = useSchemaStore(s => s.loadColumns)
  const invalidateTablesForDb = useSchemaStore(s => s.invalidateTablesForDb)
  const setTabDatabase = useTabStore(s => s.setTabDatabase)
  const pendingSql = useTabStore(s => s.pendingSqls[tab.id])
  const consumePendingSql = useTabStore(s => s.consumePendingSql)
  const addEntry = useQueryLogStore(s => s.addEntry)

  // Load SQL injected from query log
  useEffect(() => {
    if (pendingSql !== undefined) {
      setSql(pendingSql.sql)
      if (pendingSql.database) setTabDatabase(tab.id, pendingSql.database)
      consumePendingSql(tab.id)
    }
  }, [pendingSql, consumePendingSql, setTabDatabase, tab.id])

  useEffect(() => {
    setResultSortActive(false)
  }, [resultIdx, results.length])

  const session = useSessionStore(s => s.sessions.find(x => x.id === tab.sessionId))
  const allDbs = databases[tab.sessionId] ?? []
  const filteredDbs = session?.selected_databases?.length
    ? allDbs.filter(db => session.selected_databases!.includes(db))
    : allDbs
  // Always include the currently-active database even if it's outside selected_databases
  // (e.g. injected from query log)
  const dbList = tab.database && !filteredDbs.includes(tab.database)
    ? [...filteredDbs, tab.database]
    : filteredDbs

  useEffect(() => {
    void loadDatabases(tab.sessionId)
  }, [tab.sessionId, loadDatabases])

  // Synchronously extract alias→table map from the current SQL (no debounce needed — pure string parsing)
  const aliasMap = useMemo(() => {
    const map: Record<string, string> = {}
    // FROM/JOIN table [AS alias] or FROM/JOIN table alias (implicit MySQL syntax)
    // Captures: m[1]=tableName, m[2]=explicit AS alias, m[3]=implicit alias
    const fromJoinMatches = [...sql.matchAll(
      /(?:FROM|JOIN)\s+`?(?:\w+`?\.`?)?(\w+)`?(?:\s+AS\s+(\w+)|\s+(?!ON\b|WHERE\b|SET\b|INNER\b|LEFT\b|RIGHT\b|OUTER\b|CROSS\b|JOIN\b|HAVING\b|GROUP\b|ORDER\b|LIMIT\b|UNION\b|AND\b|OR\b|SELECT\b|INTO\b|USING\b)(\w+))?/gi
    )]
    for (const m of fromJoinMatches) {
      const alias = m[2] || m[3]
      if (alias && !SQL_KW.has(alias.toUpperCase())) map[alias] = m[1]
    }
    // Comma-separated tables: , table [AS alias] or , table alias
    // Captures: m[1]=tableName, m[2]=explicit AS alias, m[3]=implicit alias
    const commaMatches = [...sql.matchAll(
      /,\s*`?(?:\w+`?\.`?)?(\w+)`?(?:\s+AS\s+(\w+)|\s+(?!WHERE\b|SET\b|ON\b|LIMIT\b)(\w+))?(?:\s*,|\s+WHERE\b|\s+SET\b|\s+ON\b|\s+LIMIT\b|$)/gi
    )]
    for (const m of commaMatches) {
      const alias = m[2] || m[3]
      if (alias && !SQL_KW.has(alias.toUpperCase())) map[alias] = m[1]
    }
    return map
  }, [sql])

  const schema = useMemo(() => {
    if (!tab.database) return {}
    const tbls = tables[`${tab.sessionId}/${tab.database}`] ?? []
    const result: Record<string, string[]> = {}
    for (const tbl of tbls) {
      const key = `${tab.sessionId}/${tab.database}/${tbl.name}`
      result[tbl.name] = (columns[key] ?? []).map(c => c.name)
    }
    // Inject alias entries so `alias.col` completion works via schemaCompletionSource.
    // Skip if the alias name is already a real table (avoids clobbering real entries).
    for (const [alias, tableName] of Object.entries(aliasMap)) {
      if (result[tableName] && !result[alias]) {
        result[alias] = result[tableName]
      }
    }
    return result
  }, [tab.sessionId, tab.database, tables, columns, aliasMap])

  // Load table names eagerly (single fast request)
  useEffect(() => {
    if (!tab.database) return
    void loadTables(tab.sessionId, tab.database)
  }, [tab.sessionId, tab.database, loadTables])

  // Load user-defined functions for autocomplete
  useEffect(() => {
    if (!tab.database) return
    api.getFunctions(tab.sessionId, tab.database)
      .then(setFunctions)
      .catch(() => setFunctions([]))
  }, [tab.sessionId, tab.database])

  // Lazy: load columns only for tables referenced in the current SQL
  useEffect(() => {
    if (!tab.database) return
    const timer = setTimeout(() => {
      const fromJoinMatches = [...sql.matchAll(/(?:FROM|JOIN|INTO|UPDATE|TABLE)\s+`?(?:\w+`?\.`?)?(\w+)`?/gi)]
      const commaMatches = [...sql.matchAll(/,\s*`?(?:\w+`?\.`?)?(\w+)`?\s*(?:AS\s+\w+\s*)?(?:,|WHERE\b|SET\b|ON\b|LIMIT\b|$)/gi)]
      const names = [...new Set([...fromJoinMatches, ...commaMatches].map(m => m[1]))]
      for (const name of names) {
        void loadColumns(tab.sessionId, tab.database!, name)
      }
    }, 300)
    return () => clearTimeout(timer)
  }, [sql, tab.sessionId, tab.database, loadColumns])

  const handleWordWrapChange = useCallback((wrap: boolean) => {
    setWordWrap(wrap)
    localStorage.setItem(KEY_WORD_WRAP, String(wrap))
  }, [])

  const handleEditorDividerMouseDown = (e: React.MouseEvent) => {
    e.preventDefault()
    const start = { startY: e.clientY, startHeight: editorHeight }
    const onMove = (ev: MouseEvent) => {
      const containerHeight = editorContainerRef.current!.clientHeight
      const maxH = Math.floor(containerHeight * MAX_EDITOR_HEIGHT_FRACTION)
      const next = Math.max(
        MIN_EDITOR_HEIGHT,
        Math.min(maxH, start.startHeight + ev.clientY - start.startY)
      )
      setEditorHeight(next)
      localStorage.setItem(KEY_EDITOR_HEIGHT, String(next))
    }
    const onUp = () => {
      document.removeEventListener('mousemove', onMove)
      document.removeEventListener('mouseup', onUp)
      // Ask CodeMirror to remeasure layout after drag resize
      editorRef.current?.view?.requestMeasure()
    }
    document.addEventListener('mousemove', onMove)
    document.addEventListener('mouseup', onUp)
  }

  const handleEditorDividerKeyDown = (e: React.KeyboardEvent) => {
    if (e.key !== 'ArrowUp' && e.key !== 'ArrowDown') return
    e.preventDefault()
    const containerHeight = editorContainerRef.current!.clientHeight
    const maxHeight = Math.floor(containerHeight * MAX_EDITOR_HEIGHT_FRACTION)
    const delta = e.key === 'ArrowUp' ? -16 : 16
    const next = Math.max(MIN_EDITOR_HEIGHT, Math.min(maxHeight, editorHeight + delta))
    setEditorHeight(next)
    localStorage.setItem(KEY_EDITOR_HEIGHT, String(next))
    editorRef.current?.view?.requestMeasure()
  }

  const bulkOperationCounts = useMemo(() => {
    const counts: Record<string, number> = { INSERT: 0, UPDATE: 0, DELETE: 0 }
    for (const stmt of bulkStatements) {
      const token = statementFirstToken(stmt)
      if (token in counts) counts[token] += 1
    }
    return bulkValidation?.operation_counts ?? counts
  }, [bulkStatements, bulkValidation])

  const run = async () => {
    if (!sql.trim()) return

    const view = editorRef.current?.view
    const selection = view
      ? view.state.sliceDoc(view.state.selection.main.from, view.state.selection.main.to).trim()
      : ''
    const toRun = selection || sql.trim()
    const statements = splitStatements(toRun)
    if (statements.length === 0) return

    setRunning(true)
    setBulkCancelled(false)
    setBulkStatements(statements)
    setBulkValidation(null)
    const newResults: ExecutedQueryResult[] = []
    const executionId = randomId()
    // Set when this run hands off to the bulk confirmation dialog. It must be a
    // local, not the `bulkConfirm` state: the state value captured by this
    // closure is the one from before `setBulkConfirm` was called, so reading it
    // in `finally` was always falsy and wiped the results the dialog was about
    // to show.
    let awaitingConfirmation = false
    const succeededStatements: string[] = []
    try {
      if (shouldTryFastExecute(statements)) {
        const controller = new AbortController()
        abortControllerRef.current = controller
        activeScriptExecutionRef.current = executionId
        const start = Date.now()
        const validation = await api.validateScriptQuery(
          tab.sessionId,
          { execution_id: executionId, sql: toRun, database: tab.database, tab_id: tab.id },
          controller.signal,
        )

        if (!validation.ok) {
          const result: QueryResult = {
            columns: ['Field', 'Value'],
            rows: [
              ['Status', 'Unsupported large write script'],
              ['Statement count', validation.statement_count],
              ['Rejected statement', validation.rejected_statement_index !== null && validation.rejected_statement_index !== undefined ? validation.rejected_statement_index + 1 : ''],
              ['Preview', validation.rejected_statement_preview ?? ''],
            ],
            row_count: 4,
            exec_time_ms: Date.now() - start,
            error: formatScriptError(validation.error),
          }
          newResults.push({ id: `${executionId}-bulk`, result, sql: toRun })
          try {
            addEntry({
              sql: toRun,
              sessionId: tab.sessionId,
              database: tab.database,
              execTimeMs: result.exec_time_ms,
              error: result.error,
            })
          } catch { /* ignore localStorage errors */ }
          return
        }

        setBulkValidation(validation)

        if (needsBulkConfirmation(validation)) {
          awaitingConfirmation = true
          setBulkConfirm({ validation, sql: toRun, toRun })
          return
        }

        // INSERT-only: execute without confirmation
        await executeBulkScript(executionId, toRun, statements, tab.database, tab.sessionId, tab.id, controller.signal, start, newResults, validation.operation_counts)
        return
      }

      if (shouldUseSequentialExecute(statements)) {
        const controller = new AbortController()
        abortControllerRef.current = controller
        activeScriptExecutionRef.current = executionId
        const start = Date.now()
        let scriptResult: SequentialScriptResult
        try {
          scriptResult = await api.executeSequentialScriptQuery(
            tab.sessionId,
            {
              execution_id: executionId,
              sql: toRun,
              database: tab.database,
              limit,
              tab_id: tab.id,
            },
            controller.signal,
          )
        } catch (error) {
          const cancelled = (error as Error).name === 'AbortError'
          scriptResult = {
            ok: false,
            execution_id: executionId,
            statement_count: statements.length,
            statements_executed: 0,
            exec_time_ms: Date.now() - start,
            error: cancelled
              ? 'Script cancelled; earlier statement effects may already be committed.'
              : (error as Error).message || String(error),
            result_sets: [],
          }
        }

        for (const resultSet of scriptResult.result_sets) {
          const id = `${executionId}-${resultSet.statement_index}-${resultSet.result_set_index}`
          newResults.push({ id, result: resultSet.result, sql: resultSet.sql })
          try {
            addEntry({
              sql: resultSet.sql,
              sessionId: tab.sessionId,
              database: tab.database,
              rowCount: resultSet.result.row_count ?? undefined,
              affectedRows: resultSet.result.affected_rows ?? undefined,
              execTimeMs: resultSet.result.exec_time_ms,
              error: resultSet.result.error ?? undefined,
            })
          } catch { /* ignore localStorage errors */ }
          if (!resultSet.result.error && resultSet.result_set_index === 0) {
            succeededStatements.push(resultSet.sql)
          }
        }
        if (
          scriptResult.error
          && !scriptResult.result_sets.some(resultSet => resultSet.result.error)
        ) {
          const result: QueryResult = {
            columns: [],
            rows: [],
            row_count: 0,
            exec_time_ms: scriptResult.exec_time_ms,
            error: scriptResult.error,
          }
          newResults.push({ id: `${executionId}-sequence-error`, result, sql: toRun })
          try {
            addEntry({
              sql: toRun,
              sessionId: tab.sessionId,
              database: tab.database,
              execTimeMs: result.exec_time_ms,
              error: result.error,
            })
          } catch { /* ignore localStorage errors */ }
        }
        return
      }

      for (const [statementIdx, stmt] of statements.entries()) {
        const controller = new AbortController()
        abortControllerRef.current = controller
        const start = Date.now()
        let r: QueryResult
        try {
          r = await api.executeQuery(tab.sessionId, stmt, tab.database, limit, controller.signal, `${executionId}-${statementIdx}`, tab.id)
        } catch (e) {
          if ((e as Error).name === 'AbortError') {
            try { addEntry({ sql: stmt, sessionId: tab.sessionId, database: tab.database, execTimeMs: Date.now() - start, cancelled: true }) } catch { /* ignore localStorage errors */ }
            break
          }
          throw e
        }
        newResults.push({ id: `${executionId}-${statementIdx}`, result: r, sql: stmt })
        try {
          addEntry({
            sql: stmt,
            sessionId: tab.sessionId,
            database: tab.database,
            rowCount: r.row_count ?? undefined,
            execTimeMs: r.exec_time_ms ?? (Date.now() - start),
            error: r.error ?? undefined,
          })
        } catch { /* ignore localStorage errors */ }
        if (r.error) break
        succeededStatements.push(stmt)
      }
    } finally {
      abortControllerRef.current = null
      activeScriptExecutionRef.current = null
      if (!awaitingConfirmation) {
        setResults(newResults)
        setResultIdx(0)
      }
      if (tab.sessionId && tab.database && statementsChangeSchema(succeededStatements)) {
        invalidateTablesForDb(tab.sessionId, tab.database)
        void loadTables(tab.sessionId, tab.database)
      }
      setRunning(false)
    }
  }

  const executeBulkScript = async (
    executionId: string,
    toRun: string,
    statements: string[],
    database: string | undefined,
    sessionId: string,
    tabId: string,
    signal: AbortSignal,
    start: number,
    newResults: ExecutedQueryResult[],
    operationCounts: Record<string, number> = {},
  ) => {
    let scriptResult: ScriptQueryResult
    try {
      scriptResult = await api.executeScriptQuery(
        sessionId,
        { execution_id: executionId, sql: toRun, database, tab_id: tabId },
        signal,
      )
    } catch (e) {
      if ((e as Error).name === 'AbortError') {
        setBulkCancelled(true)
        scriptResult = {
          ok: false,
          execution_id: executionId,
          statements_executed: 0,
          affected_rows: 0,
          exec_time_ms: Date.now() - start,
          rolled_back: true,
          error: {
            code: 'CANCELLED_ROLLED_BACK',
            problem: 'Large write script was cancelled.',
            cause: 'Lagun sent a cancel request for this execution.',
            fix: 'Check target rows before rerunning if the connection dropped during cancellation.',
            docs_url: '/docs/bulk-execution#cancellation',
          },
        }
      } else {
        scriptResult = {
          ok: false,
          execution_id: executionId,
          statements_executed: 0,
          affected_rows: 0,
          exec_time_ms: Date.now() - start,
          rolled_back: false,
          error: {
            code: 'OUTCOME_UNKNOWN',
            problem: 'Large write script outcome is unknown.',
            cause: (e as Error).message || 'The request failed before Lagun received a final commit or rollback response.',
            fix: 'Check the target rows before rerunning the script.',
            docs_url: '/docs/bulk-execution#outcome-unknown',
          },
        }
      }
    }
    const result = scriptResultToQueryResult(scriptResult)
    newResults.push({ id: `${executionId}-bulk`, result, sql: toRun, scriptResult })
    try {
      const previewSql = scriptResult.statements_executed > 0
        ? toRun.slice(0, 500) + (toRun.length > 500 ? '…' : '')
        : toRun
      addEntry({
        sql: previewSql,
        sessionId,
        database,
        affectedRows: scriptResult.affected_rows,
        execTimeMs: scriptResult.exec_time_ms,
        error: result.error,
        cancelled: scriptResult.error?.code === 'CANCELLED_ROLLED_BACK',
        bulk: {
          statementCount: scriptResult.error?.code === 'CANCELLED_ROLLED_BACK' ? statements.length : scriptResult.statements_executed,
          operationCounts,
          rolledBack: scriptResult.rolled_back,
          failedStatementIndex: scriptResult.failed_statement_index,
          fullSql: toRun,
        },
      })
    } catch { /* ignore localStorage errors */ }
  }

  const handleBulkConfirm = async () => {
    const { sql: toRun, validation } = bulkConfirm!
    setBulkConfirm(null)

    setRunning(true)
    setBulkCancelled(false)
    setBulkValidation(validation)
    const newResults: ExecutedQueryResult[] = []
    const executionId = randomId()
    try {
      const controller = new AbortController()
      abortControllerRef.current = controller
      activeScriptExecutionRef.current = executionId
      const start = Date.now()
      const statements = splitStatements(toRun)
      await executeBulkScript(executionId, toRun, statements, tab.database, tab.sessionId, tab.id, controller.signal, start, newResults, validation.operation_counts)
    } finally {
      abortControllerRef.current = null
      activeScriptExecutionRef.current = null
      setResults(newResults)
      setResultIdx(0)
      setRunning(false)
    }
  }

  const handleCancel = async () => {
    if (cancellingRef.current) return
    cancellingRef.current = true
    const executionId = activeScriptExecutionRef.current
    if (executionId) setBulkCancelled(true)
    abortControllerRef.current?.abort()
    abortControllerRef.current = null
    activeScriptExecutionRef.current = null
    try {
      if (executionId) await api.killScriptQuery(tab.sessionId, executionId)
      else await api.killQuery(tab.sessionId)
    } catch { /* ignore */ }
    finally { cancellingRef.current = false }
  }

  return (
    <div className="flex flex-col h-full min-h-0" ref={editorContainerRef}>
      <div style={{ height: editorHeight }} className="flex-shrink-0">
        <QueryEditor
          value={sql}
          onChange={setSql}
          onRun={run}
          onCancel={handleCancel}
          running={running}
          database={tab.database}
          databases={dbList}
          onDatabaseChange={db => setTabDatabase(tab.id, db)}
          schema={schema}
          functions={functions}
          limit={limit}
          onLimitChange={setLimit}
          editorRef={editorRef}
          wordWrap={wordWrap}
          onWordWrapChange={handleWordWrapChange}
        />
      </div>
      <button
        type="button"
        aria-label="Resize query editor"
        onMouseDown={handleEditorDividerMouseDown}
        onKeyDown={handleEditorDividerKeyDown}
        className="h-1.5 w-full flex-shrink-0 cursor-row-resize border-0 bg-surface-800 p-0 transition-colors hover:bg-brand-700 focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400"
      />
      <div className="flex-1 overflow-hidden flex flex-col min-h-0">
        {results.length > 1 && (
          <div className="flex flex-shrink-0 bg-surface-900 border-b border-surface-800 overflow-x-auto">
            {results.map((entry, i) => (
              <button
                key={i}
                type="button"
                onClick={() => setResultIdx(i)}
                className={`relative px-3 py-1 text-xs whitespace-nowrap border-r border-surface-800 transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-400 ${
                  resultIdx === i
                    ? 'bg-surface-950 text-slate-200'
                    : 'text-muted hover:text-slate-200 hover:bg-surface-800'
                }`}
              >
                {resultIdx === i && <m.span layoutId={`active-result-${tab.id}`} className="absolute inset-x-0 top-0 h-0.5 bg-brand-500" transition={surfaceTransition} />}
                {entry.result.error
                  ? `✗ Result ${i + 1}`
                  : entry.result.columns.length > 0
                    ? `Result ${i + 1} (${formatRowCount(entry.result.row_count)})${entry.result.truncated ? ' — truncated' : ''}`
                    : `Result ${i + 1} (${entry.result.affected_rows ?? 0} affected)`}
              </button>
            ))}
          </div>
        )}
        <div className="flex-1 min-h-0 overflow-hidden">
          <AnimatePresence initial={false} mode="wait">
          {results.length > 0 ? (
            <m.div
              key={results[resultIdx].id}
              initial={{ opacity: 0 }}
              animate={{ opacity: 1, transition: surfaceTransition }}
              exit={{ opacity: 0, transition: exitTransition }}
              className="h-full"
            >
            {results[resultIdx].scriptResult ? (
              <div className="p-4 overflow-y-auto h-full">
                <Suspense fallback={null}>
                  <BulkResultSummary
                    result={results[resultIdx].scriptResult!}
                    statements={bulkStatements}
                  />
                </Suspense>
              </div>
            ) : (
              <Suspense fallback={<LoadingState label="Preparing results…" />}>
                <ResultGrid
                  key={results[resultIdx].id}
                  ref={gridRef}
                  result={results[resultIdx].result}
                  onSortActiveChange={setResultSortActive}
                />
              </Suspense>
            )}
            </m.div>
          ) : (
            <m.div key="no-results" initial={{ opacity: 0 }} animate={{ opacity: 1, transition: surfaceTransition }} className="flex items-center justify-center h-full text-muted text-sm">
              Press {isMac ? '⌘Enter' : 'Ctrl+Enter'} to run a query
            </m.div>
          )}
          </AnimatePresence>
        </div>
      </div>
      <div className="flex items-center border-t border-surface-800">
        <div className="flex-1">
          <ResultToolbar result={results[resultIdx]?.result ?? null} running={running} />
        </div>
        {results[resultIdx] && !results[resultIdx].result.error && results[resultIdx].result.columns.length > 0 && (
          <div className="flex items-center">
            <button
              type="button"
              onClick={() => gridRef.current?.clearSort()}
              disabled={!resultSortActive}
              className={`flex items-center gap-1 px-3 py-1.5 text-xs transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-400 disabled:cursor-default ${
                resultSortActive
                  ? 'text-brand-400 hover:text-brand-300'
                  : 'text-muted'
              }`}
              title="Clear result sorting"
            >
              <ArrowUpDown size={12} /> Clear Sort
            </button>
            <button
              type="button"
              onClick={() => {
                setQueryExportContext(buildQueryExportContext(results[resultIdx], gridRef.current))
              }}
              className="flex items-center gap-1 px-3 py-1.5 text-xs text-muted hover:text-slate-300 transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-400"
              title="Export result"
            >
              <Download size={12} /> Export
            </button>
          </div>
        )}
      </div>

      <Suspense fallback={null}>
        {queryExportEverOpened && (
          <ExportDialog
            open={queryExportContext !== null && !!tab.database}
            onClose={() => setQueryExportContext(null)}
            sessionId={tab.sessionId}
            database={tab.database ?? ''}
            table="query_result"
            sql={queryExportContext?.sql}
            rowsOverride={queryExportContext?.rowsOverride}
            rowsOverrideLabel="displayed rows"
          />
        )}
      </Suspense>

      <Suspense fallback={null}>
        {bulkConfirmEverOpened && (
          <BulkConfirmDialog
            open={bulkConfirm !== null}
            validation={bulkConfirm?.validation}
            database={tab.database}
            statements={bulkStatements}
            onConfirm={handleBulkConfirm}
            onClose={() => { setBulkConfirm(null); setBulkStatements([]); setBulkValidation(null) }}
          />
        )}
      </Suspense>

      {(running || bulkConfirm || bulkValidation) && bulkStatements.length >= FAST_EXECUTE_THRESHOLD && results.length === 0 && (
        <div className="flex-shrink-0 bg-surface-900 border-t border-surface-800 px-3 py-1.5 text-xs text-muted">
          Large write script: {(bulkValidation?.statement_count ?? bulkStatements.length).toLocaleString()} statements
          <span className="ml-1">
            ({Object.entries(bulkOperationCounts).filter(([, n]) => n > 0).map(([op, n]) => `${n} ${op}`).join(', ')})
          </span>
          <span className="ml-1">Mode: one transaction.</span>
        </div>
      )}

      {running && bulkStatements.length >= FAST_EXECUTE_THRESHOLD && (
        <div className="flex-shrink-0 bg-brand-950 border-t border-brand-800/50 px-3 py-1.5 text-xs text-brand-300">
          {bulkCancelled ? 'Cancelling and rolling back…' : `Executing ${bulkStatements.length.toLocaleString()} statements in one transaction…`}
        </div>
      )}
    </div>
  )
}

function TableTab({ tab, active = true }: Props) {
  const reduceMotion = useReducedMotion()
  const stagedBarRef = useRef<HTMLDivElement>(null)
  const initialDataState = normalizeDataTabState(tab.dataState)
  const [view, setView] = useState<'schema' | 'data'>(initialDataState.view)
  const [schemaRefreshTrigger, setSchemaRefreshTrigger] = useState(0)
  const [schemaVisited, setSchemaVisited] = useState(initialDataState.view === 'schema')
  const [dataVisited, setDataVisited] = useState(initialDataState.view === 'data')
  const [result, setResult] = useState<QueryResult | null>(null)
  const [columns, setColumns] = useState<ColumnInfo[]>([])
  const [rowKey, setRowKey] = useState<RowKeyInfo | null>(null)
  const [initialLoading, setInitialLoading] = useState(false)
  const viewHandoff = useHandoff(view, view === 'data' ? initialLoading : false)
  const [refreshing, setRefreshing] = useState(false)
  const [limit, setLimit] = useState(initialDataState.limit)
  const [statusMsg, setStatusMsg] = useState<string | null>(null)
  const [selectedRows, setSelectedRows] = useState<Record<string, unknown>[]>([])
  const [dataExportContext, setDataExportContext] = useState<DataExportContext | null>(null)
  const [functions, setFunctions] = useState<string[]>([])
  const [dataSortActive, setDataSortActive] = useState(false)
  const gridRef = useRef<ResultGridHandle>(null)
  const scrollToTopOnNextResultRef = useRef(false)
  const [showImport, setShowImport] = useState(false)
  // Same mount gating as the query tab: keep the lazy chunks out of the first
  // render while still keeping the dialog mounted for its exit animation once
  // it has been opened.
  const dataExportEverOpened = useEverOpened(dataExportContext !== null && !!tab.database && !!tab.table)
  const importDialogEverOpened = useEverOpened(showImport && !!tab.database)
  const [showChangeReview, setShowChangeReview] = useState(false)
  const [deleteRowsTarget, setDeleteRowsTarget] = useState<Record<string, unknown>[] | null>(null)
  const [globalSearch, setGlobalSearch] = useState(initialDataState.globalSearch)
  const [whereFilter, setWhereFilter] = useState(initialDataState.whereFilter)
  const [appliedWhere, setAppliedWhere] = useState(initialDataState.appliedWhere)
  const [showFilterBar, setShowFilterBar] = useState(initialDataState.showFilterBar)
  const [filterHistory, setFilterHistory] = useState<string[]>(() => loadFilterHistory(tab.database, tab.table))
  const [filterWordWrap, setFilterWordWrap] = useState(() => {
    const saved = localStorage.getItem(KEY_FILTER_WORD_WRAP)
    return saved !== null ? saved === 'true' : true
  })
  // Reload history if the tab is rebound to a different table.
  useEffect(() => {
    setFilterHistory(loadFilterHistory(tab.database, tab.table))
  }, [tab.database, tab.table])
  const [hiddenColumns, setHiddenColumns] = useState<Set<string>>(new Set())
  const [showColPicker, setShowColPicker] = useState(false)
  const [colSearch, setColSearch] = useState('')
  const [sortColsAlpha, setSortColsAlpha] = useState(false)
  const [pendingChanges, setPendingChanges] = useState<
    Map<string, { original: Record<string, unknown>; changes: Record<string, unknown> }>
  >(new Map())
  const [insertDrafts, setInsertDrafts] = useState<Map<string, Record<string, unknown>>>(new Map())
  const [insertDraftAnchors, setInsertDraftAnchors] = useState<Map<string, InsertDraftAnchor>>(new Map())
  const pendingChangesRef = useRef(pendingChanges)
  const insertDraftsRef = useRef(insertDrafts)
  useEffect(() => {
    pendingChangesRef.current = pendingChanges
    insertDraftsRef.current = insertDrafts
  })
  const loadAbortRef = useRef<AbortController | null>(null)
  const loadSeqRef = useRef(0)
  const loadExecutionIdRef = useRef<string | null>(null)
  const loadCancellationRef = useRef<Promise<void>>(Promise.resolve())
  const colPickerRef = useRef<HTMLDivElement>(null)
  const colSearchRef = useRef<HTMLInputElement>(null)
  const schemaPanelRef = useRef<HTMLDivElement | null>(null)
  const dataPanelRef = useRef<HTMLDivElement | null>(null)
  // Both view panels stay mounted so switching views cross-fades instead of
  // remounting the grid, so the hidden one has to be taken out of the tab order
  // here. The ref callbacks cannot do it: motion keeps its own ref identity, so
  // React attaches ours once at mount and the panel we switch away from kept
  // `inert = false` — its buttons stayed tabbable under `aria-hidden="true"`
  // (reproduced in Firefox, Chromium and jsdom).
  useEffect(() => {
    if (schemaPanelRef.current) schemaPanelRef.current.inert = view !== 'schema'
    if (dataPanelRef.current) dataPanelRef.current.inert = view !== 'data'
  }, [view, schemaVisited, dataVisited])
  const addEntry = useQueryLogStore(s => s.addEntry)
  const setTableDataState = useTabStore(s => s.setTableDataState)
  const setTabDirty = useTabStore(s => s.setTabDirty)
  const invalidateTablesForDb = useSchemaStore(s => s.invalidateTablesForDb)
  const loadTables = useSchemaStore(s => s.loadTables)
  const loadColumns = useSchemaStore(s => s.loadColumns)
  const loadRowKey = useSchemaStore(s => s.loadRowKey)

  const pkColumns = useMemo(() =>
    columns.filter(c => c.is_primary_key).map(c => c.name),
    [columns],
  )
  const uniqueRowKeyColumns = useMemo(() =>
    rowKey?.columns ?? [],
    [rowKey],
  )
  // A table with no usable key is matched by every column it displays. The
  // server adds LIMIT 1, so the edit still changes at most one row.
  const rowKeyColumns = useMemo(() =>
    uniqueRowKeyColumns.length > 0 ? uniqueRowKeyColumns : columns.map(c => c.name),
    [columns, uniqueRowKeyColumns],
  )

  const loadData = async (overrideLimit?: number, searchOverride?: string, whereOverride?: string, commitWhereOnSuccess?: string, resetScrollOnSuccess = false) => {
    if (!tab.database || !tab.table) return
    const effectiveLimit = overrideLimit ?? limit
    const effectiveSearch = searchOverride !== undefined ? searchOverride : globalSearch
    const effectiveWhere = whereOverride !== undefined ? whereOverride : appliedWhere
    const requestSeq = ++loadSeqRef.current

    // Abort browser work immediately, then wait for targeted MySQL cancellation.
    // Every newer caller shares the same cancellation promise; only the latest
    // sequence proceeds to another database scan.
    const previousExecutionId = loadExecutionIdRef.current
    loadAbortRef.current?.abort()
    loadAbortRef.current = null
    loadExecutionIdRef.current = null
    if (previousExecutionId) {
      loadCancellationRef.current = api
        .killQueryExecution(tab.sessionId, previousExecutionId)
        .then(() => undefined)
        .catch(() => undefined)
    }
    await loadCancellationRef.current
    if (loadSeqRef.current !== requestSeq) return

    const controller = new AbortController()
    const executionId = randomId()
    loadAbortRef.current = controller
    loadExecutionIdRef.current = executionId

    setSelectedRows([])
    if (result === null) {
      setInitialLoading(true)
    } else {
      setRefreshing(true)
    }

    const started = performance.now()
    try {
      const metadataStarted = performance.now()
      const [cols, key] = await Promise.all([
        loadColumns(tab.sessionId, tab.database, tab.table),
        loadRowKey(tab.sessionId, tab.database, tab.table),
      ])
      const metadataMs = Math.round((performance.now() - metadataStarted) * 100) / 100
      if (
        loadAbortRef.current !== controller
        || loadExecutionIdRef.current !== executionId
        || loadSeqRef.current !== requestSeq
        || controller.signal.aborted
      ) return
      if (cols.length === 0) throw new Error('Could not load table columns.')
      setColumns(cols)
      setRowKey(key)
      const selectSql = buildTableDataSelectSql(tab.database, tab.table, cols, effectiveSearch, effectiveWhere)

      const response = await api.executeQuery(
        tab.sessionId,
        selectSql,
        undefined,
        effectiveLimit,
        controller.signal,
        executionId,
        tab.id,
      )
      if (
        loadAbortRef.current !== controller
        || loadExecutionIdRef.current !== executionId
        || loadSeqRef.current !== requestSeq
        || controller.signal.aborted
      ) return
      const res: QueryResult = response.timings
        ? {
            ...response,
            timings: { ...response.timings, metadata_ms: metadataMs },
          }
        : response
      if (shouldKeepPreviousResultOnLoad(res, result)) {
        showToast(`Refresh failed; showing previous result. ${res.error}`, 'error')
      } else {
        if (!res.error && resetScrollOnSuccess) scrollToTopOnNextResultRef.current = true
        setResult(res)
        if (!res.error && commitWhereOnSuccess !== undefined) {
          setAppliedWhere(commitWhereOnSuccess)
          // History only learns filters that actually ran — errored SQL never enters the recent list.
          if (commitWhereOnSuccess.trim()) {
            setFilterHistory(recordFilterHistory(tab.database, tab.table, commitWhereOnSuccess))
          }
        }
      }
      try { addEntry({ sql: selectSql, sessionId: tab.sessionId, database: tab.database, rowCount: res.row_count ?? undefined, execTimeMs: res.exec_time_ms ?? (performance.now() - started), error: res.error ?? undefined }) } catch { /* ignore */ }
    } catch (e) {
      if ((e as Error).name === 'AbortError') return
      showToast(
        result
          ? `Refresh failed; showing previous result. ${(e as Error).message}`
          : `Could not load data. ${(e as Error).message}`,
        'error',
      )
    } finally {
      if (loadAbortRef.current === controller) {
        loadAbortRef.current = null
        setInitialLoading(false)
        setRefreshing(false)
      }
      if (loadExecutionIdRef.current === executionId) {
        loadExecutionIdRef.current = null
      }
    }
  }

  const loadDataRef = useRef(loadData)
  loadDataRef.current = loadData

  // A filter or search can replace a long result with a short one while the
  // grid keeps its old scroll offset, which leaves the matching rows above the
  // viewport and shows only the tail of the set. Reset to the first row after
  // the new row data has rendered.
  useEffect(() => {
    if (!scrollToTopOnNextResultRef.current) return
    scrollToTopOnNextResultRef.current = false
    const frame = window.requestAnimationFrame(() => gridRef.current?.scrollToTop())
    return () => window.cancelAnimationFrame(frame)
  }, [result])

  useEffect(() => {
    // Start downloading the heavy grid while the user is still reading Schema.
    // By the time the first data request completes there should be no second
    // "Loading data grid" phase.
    void loadResultGrid()
  }, [])

  useEffect(() => {
    return () => {
      loadSeqRef.current += 1
      loadAbortRef.current?.abort()
      const executionId = loadExecutionIdRef.current
      loadAbortRef.current = null
      loadExecutionIdRef.current = null
      if (executionId) {
        void api.killQueryExecution(tab.sessionId, executionId).catch(() => undefined)
      }
    }
  }, [tab.id, tab.sessionId, tab.database, tab.table])

  const prevViewRef = useRef<'schema' | 'data'>(view)

  useEffect(() => {
    const prevView = prevViewRef.current
    prevViewRef.current = view
    if (view === 'data') {
      setDataVisited(true)
      void loadDataRef.current()
    } else {
      setSchemaVisited(true)
      // Only bump the trigger on an actual schema→…→schema switch, not on the
      // initial mount, so TableSchemaView refetches its (possibly stale) row count.
      if (prevView !== view) {
        setSchemaRefreshTrigger(n => n + 1)
      }
    }
    // result intentionally omitted — adding it would cause infinite reload on every data fetch
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [view])

  useEffect(() => {
    const nextState = normalizeDataTabState(tab.dataState)
    setView(nextState.view)
    setResult(null)
    setColumns([])
    setRowKey(null)
    setGlobalSearch(nextState.globalSearch)
    setWhereFilter(nextState.whereFilter)
    setAppliedWhere(nextState.appliedWhere)
    setShowFilterBar(nextState.showFilterBar)
    setLimit(nextState.limit)
    setHiddenColumns(new Set())
    setShowColPicker(false)
    setColSearch('')
    setPendingChanges(new Map())
    setInsertDrafts(new Map())
    setInsertDraftAnchors(new Map())
    setDataExportContext(null)
    // tab.dataState intentionally omitted — adding it would reset table state on every filter/limit change
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab.id, tab.sessionId, tab.database, tab.table])

  useEffect(() => {
    setTabDirty(tab.id, pendingChanges.size > 0 || insertDrafts.size > 0)
  }, [tab.id, pendingChanges, insertDrafts, setTabDirty])

  useEffect(() => {
    setTableDataState(tab.id, { view })
  }, [tab.id, view, setTableDataState])

  useEffect(() => {
    setTableDataState(tab.id, { globalSearch })
  }, [tab.id, globalSearch, setTableDataState])

  useEffect(() => {
    setTableDataState(tab.id, { whereFilter })
  }, [tab.id, whereFilter, setTableDataState])

  useEffect(() => {
    setTableDataState(tab.id, { appliedWhere })
  }, [tab.id, appliedWhere, setTableDataState])

  useEffect(() => {
    setTableDataState(tab.id, { showFilterBar })
  }, [tab.id, showFilterBar, setTableDataState])

  useEffect(() => {
    setTableDataState(tab.id, { limit })
  }, [tab.id, limit, setTableDataState])

  useEffect(() => {
    if (!showColPicker) return
    const handler = (e: MouseEvent) => {
      if (colPickerRef.current && !colPickerRef.current.contains(e.target as Node)) {
        setShowColPicker(false)
      }
    }
    const keyHandler = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setShowColPicker(false)
    }
    document.addEventListener('mousedown', handler)
    document.addEventListener('keydown', keyHandler)
    return () => {
      document.removeEventListener('mousedown', handler)
      document.removeEventListener('keydown', keyHandler)
    }
  }, [showColPicker])

  useEffect(() => {
    if (!showColPicker) return
    const frame = window.requestAnimationFrame(() => {
      colSearchRef.current?.focus()
      colSearchRef.current?.select()
    })
    return () => window.cancelAnimationFrame(frame)
  }, [showColPicker])

  const appliedWhereRef = useRef(appliedWhere)
  appliedWhereRef.current = appliedWhere
  const previousGlobalSearchRef = useRef(globalSearch)
  const globalSearchTimerRef = useRef<number | null>(null)

  // Debounced global search — re-queries server on every keystroke pause
  useEffect(() => {
    const previousSearch = previousGlobalSearchRef.current
    previousGlobalSearchRef.current = globalSearch
    if (!shouldDebounceDataSearch(previousSearch, globalSearch, view)) return
    const timer = window.setTimeout(() => {
      globalSearchTimerRef.current = null
      void loadDataRef.current(undefined, globalSearch, appliedWhereRef.current, undefined, true)
    }, 400)
    globalSearchTimerRef.current = timer
    return () => {
      window.clearTimeout(timer)
      if (globalSearchTimerRef.current === timer) globalSearchTimerRef.current = null
    }
  }, [globalSearch, view])

  // Load user-defined functions for autocomplete in the filter bar
  useEffect(() => {
    if (!tab.database) return
    api.getFunctions(tab.sessionId, tab.database)
      .then(setFunctions)
      .catch(() => setFunctions([]))
  }, [tab.sessionId, tab.database])

  const handleCellEdit = useCallback((params: { column: string; newValue: unknown; oldValue: unknown; data: Record<string, unknown> }) => {
    if (initialLoading || refreshing) return
    const columnInfo = columns.find(column => column.name === params.column)
    const normalized = normalizeTableCellValue(columnInfo, params.newValue)
    if (normalized.error) {
      setStatusMsg(`✗ ${normalized.error}`)
      setTimeout(() => setStatusMsg(null), 4000)
      return
    }
    const newValue = normalized.value
    const rowId = params.data.__ag_rowId as string

    if (params.data.__lagun_insertDraft) {
      setInsertDrafts(prev => {
        const next = new Map(prev)
        const draft = { ...(next.get(rowId) ?? {}) }
        draft[params.column] = newValue
        next.set(rowId, draft)
        insertDraftsRef.current = next
        return next
      })
      return
    }

    setPendingChanges(prev => {
      const next = new Map(prev)
      const existing = next.get(rowId)
      if (!existing) {
        // First edit on this row: reconstruct original by substituting oldValue for the edited cell
        const original: Record<string, unknown> = { ...params.data, [params.column]: params.oldValue }
        next.set(rowId, { original, changes: { [params.column]: newValue } })
      } else {
        const newChanges = { ...existing.changes, [params.column]: newValue }
        // If value reverted to original, drop that key
        if (newValue === existing.original[params.column]) {
          delete newChanges[params.column]
        }
        if (Object.keys(newChanges).length === 0) {
          next.delete(rowId)
        } else {
          next.set(rowId, { ...existing, changes: newChanges })
        }
      }
      pendingChangesRef.current = next
      return next
    })
  }, [columns, initialLoading, refreshing])

  const handleDuplicateRow = useCallback((row: Record<string, unknown>, mode: DuplicateRowMode) => {
    const draftId = `__insert__${Date.now()}_${randomId()}`
    const values = buildDuplicateRowDraftValues(row, columns, mode)
    setInsertDrafts(prev => {
      const next = new Map(prev)
      next.set(draftId, values)
      insertDraftsRef.current = next
      return next
    })
    setInsertDraftAnchors(prev => {
      const next = new Map(prev)
      next.set(draftId, { afterRowId: row.__ag_rowId as string })
      return next
    })
    const label = mode === 'withoutKeys' ? 'without keys' : 'with keys'
    setStatusMsg(`Duplicated row ${label} as an insert draft. Edit values, then Apply.`)
    setTimeout(() => setStatusMsg(null), 4000)
  }, [columns])

  const handleCreateEmptyRow = useCallback(() => {
    const draftId = `__insert__${Date.now()}_${randomId()}`
    const values = buildEmptyRowDraftValues(columns)
    setInsertDrafts(prev => {
      const next = new Map(prev)
      next.set(draftId, values)
      insertDraftsRef.current = next
      return next
    })
    setStatusMsg('Inserted empty row draft. Edit values, then Apply.')
    setTimeout(() => setStatusMsg(null), 4000)
  }, [columns])

  const handleApplyChanges = async () => {
    // Force-commit any in-progress cell edit before reading pending changes.
    // Without this, a just-edited cell whose blur hasn't fired yet would be
    // missing from pendingChanges — the WHERE clause would work correctly
    // (using old values) but the edit wouldn't be sent at all.
    gridRef.current?.stopEditing()
    await new Promise(resolve => setTimeout(resolve, 0))

    const currentPending = pendingChangesRef.current
    const currentDrafts = insertDraftsRef.current
    setStatusMsg(null)

    const normalizeChangeMap = (values: Record<string, unknown>) => {
      const normalizedValues: Record<string, unknown> = {}
      for (const [columnName, value] of Object.entries(values)) {
        const normalized = normalizeTableCellValue(columns.find(column => column.name === columnName), value)
        if (normalized.error) {
          setStatusMsg(`✗ ${normalized.error}`)
          setTimeout(() => setStatusMsg(null), 4000)
          return null
        }
        normalizedValues[columnName] = normalized.value
      }
      return normalizedValues
    }

    const normalizedPending = new Map<string, { original: Record<string, unknown>; changes: Record<string, unknown> }>()
    for (const [rowId, edit] of currentPending) {
      const changes = normalizeChangeMap(edit.changes)
      normalizedPending.set(rowId, { ...edit, changes: changes! })
    }
    const normalizedDrafts = new Map<string, Record<string, unknown>>()
    for (const [draftId, values] of currentDrafts) {
      const normalizedValues = normalizeChangeMap(values)
      if (!normalizedValues) return
      normalizedDrafts.set(draftId, normalizedValues)
    }

    const remainingPending = new Map(normalizedPending)
    const remainingDrafts = new Map(normalizedDrafts)
    // Edits staged while this apply's requests are in flight belong to the
    // next Apply: merge back any the per-row sync below overwrote so the
    // final reload never resurrects a stale editor value or drops pending state.
    // Match on remainingPending (not the start snapshot) so a restage of an
    // already-applied row still survives instead of being deleted with it.
    const mergeConcurrentStaged = () => {
      for (const [stagedRowId, edit] of pendingChangesRef.current) {
        if (!remainingPending.has(stagedRowId)) remainingPending.set(stagedRowId, edit)
      }
    }
    const syncPending = (next: Map<string, { original: Record<string, unknown>; changes: Record<string, unknown> }>) => {
      pendingChangesRef.current = next
      setPendingChanges(next)
    }
    const syncDrafts = (next: Map<string, Record<string, unknown>>) => {
      insertDraftsRef.current = next
      setInsertDrafts(next)
    }

    for (const [rowId, { original, changes }] of normalizedPending) {
      const primary_key: Record<string, unknown> = {}
      rowKeyColumns.forEach(pk => { primary_key[pk] = original[pk] })
      const start = Date.now()
      const r = await api.rowUpdate(tab.sessionId, {
        database: tab.database!,
        table: tab.table!,
        primary_key,
        updates: changes,
      })
      try {
        addEntry({
          sql: r.data?.sql_executed ||
            `-- UPDATE ${tab.database}.${tab.table} rejected: ${r.ok ? 'no SQL returned' : r.error}`,
          sessionId: tab.sessionId,
          database: tab.database,
          affectedRows: r.ok ? r.data.affected_rows : undefined,
          execTimeMs: Date.now() - start,
          error: r.ok ? r.data.error ?? undefined : r.error,
        })
      } catch { /* ignore */ }
      if (!r.ok || r.data.ok === false) {
        mergeConcurrentStaged()
        syncPending(new Map(remainingPending))
        showToast(
          r.ok ? (r.data.error ?? 'Update failed') : r.error,
          'error',
        )
        return
      }
      if (r.data.affected_rows === 0) {
        mergeConcurrentStaged()
        syncPending(new Map(remainingPending))
        showToast('Update matched 0 rows — the row may have been modified or deleted since it was loaded.', 'error')
        return
      }
      remainingPending.delete(rowId)
      syncPending(new Map(remainingPending))
      // Immutable update, only after the server write succeeded: fresh row
      // array for the edited row, untouched references for the rest.
      setResult(prev => applyEditsToRows(prev, new Map([[rowId, { original, changes }]]), rowKeyColumns, uniqueRowKeyColumns))
    }
    for (const [draftId, values] of normalizedDrafts) {
      const start = Date.now()
      const r = await api.rowInsert(tab.sessionId, {
        database: tab.database!,
        table: tab.table!,
        values,
      })
      try {
        addEntry({
          sql: r.data?.sql_executed ||
            `-- INSERT INTO \`${tab.database}\`.\`${tab.table}\` rejected: ${r.ok ? 'no SQL returned' : r.error}`,
          sessionId: tab.sessionId,
          database: tab.database,
          affectedRows: r.ok ? r.data.affected_rows ?? 1 : 0,
          execTimeMs: Date.now() - start,
          error: r.ok ? r.data.error ?? undefined : r.error,
        })
      } catch { /* ignore */ }
      if (!r.ok || r.data.ok === false) {
        mergeConcurrentStaged()
        syncPending(new Map(remainingPending))
        showToast(
          r.ok ? (r.data.error ?? 'Insert failed') : r.error,
          'error',
        )
        void loadData()
        return
      }
      remainingDrafts.delete(draftId)
      syncDrafts(new Map(remainingDrafts))
      setInsertDraftAnchors(previous => {
        const next = new Map(previous)
        next.delete(draftId)
        return next
      })
    }
    setInsertDraftAnchors(new Map())
    const updatedCount = normalizedPending.size
    const insertedCount = normalizedDrafts.size
    if (updatedCount > 0 && insertedCount > 0) {
      showToast(
        `Updated ${updatedCount} row${updatedCount === 1 ? '' : 's'} and inserted ${insertedCount} row${insertedCount === 1 ? '' : 's'}.`,
        'success',
      )
    } else if (updatedCount > 0) {
      showToast(`Updated ${updatedCount} row${updatedCount === 1 ? '' : 's'}.`, 'success')
    } else {
      showToast(`Inserted ${insertedCount} row${insertedCount === 1 ? '' : 's'}.`, 'success')
    }

    // Rows already merged one at a time above match the server writes, and
    // pending refs/state were cleared for exactly those rows. Merge back
    // concurrent staged edits so the final reload never resurrects a stale
    // editor value or drops pending state.
    mergeConcurrentStaged()
    syncPending(new Map(remainingPending))
    invalidateTablesForDb(tab.sessionId!, tab.database!)
    void loadTables(tab.sessionId!, tab.database!)
    void loadData()
  }

  const confirmApplyChanges = async () => {
    setShowChangeReview(false)
    await handleApplyChanges()
  }

  const handleDiscardChanges = () => {
    // Clear refs sync: state sync via effect runs post-render, same-tick
    // apply would otherwise read stale ref and resurrect discarded edits.
    pendingChangesRef.current = new Map()
    insertDraftsRef.current = new Map()
    setPendingChanges(new Map())
    setInsertDrafts(new Map())
    setInsertDraftAnchors(new Map())
    void loadData()
  }

  const handleDeleteRows = async (rows: Record<string, unknown>[]) => {
    const primary_keys = rows.map(row => Object.fromEntries(rowKeyColumns.map(pk => [pk, row[pk]])))
    // Transport errors and rejected statements both return `{ ok: false }` and show as error toasts.
    const r = await api.rowDelete(tab.sessionId, {
      database: tab.database!,
      table: tab.table!,
      primary_keys,
    })
    if (!r.ok || r.data.ok === false) {
      const error = r.ok ? (r.data.error ?? 'Delete failed') : r.error
      showToast(error, 'error')
      try {
        addEntry({
          sql: r.data?.sql_executed ||
            `-- DELETE FROM \`${tab.database}\`.\`${tab.table}\` rejected: ${error}`,
          sessionId: tab.sessionId,
          database: tab.database,
          execTimeMs: 0,
          error,
        })
      } catch { /* ignore */ }
      return
    }
    if (r.data.affected_rows === 0) {
      showToast('Delete matched 0 rows — the row may have changed since it was loaded.', 'error')
      try { addEntry({ sql: r.data.sql_executed || `-- DELETE FROM \`${tab.database}\`.\`${tab.table}\` matched 0 rows`, sessionId: tab.sessionId, database: tab.database, affectedRows: 0, execTimeMs: 0 }) } catch { /* ignore */ }
      void loadData()
      return
    }

    // Optimistically remove deleted rows from the local result state
    setResult(prev => filterDeletedRows(prev, rows, rowKeyColumns))

    // Clear selected rows for deleted items (both React state and AG Grid internal selection)
    setSelectedRows(prev => {
      const deletedKeys = deletedRowKeys(rows, rowKeyColumns)
      return prev.filter(row => {
        const key = rowKeyColumns.map(pk => String(row[pk])).join('\x00')
        return !deletedKeys.has(key)
      })
    })
    gridRef.current?.deselectAll()

    showToast(`Deleted ${r.data.affected_rows} row${r.data.affected_rows !== 1 ? 's' : ''}.`, 'success')
    try { addEntry({ sql: r.data.sql_executed || `DELETE FROM \`${tab.database}\`.\`${tab.table}\``, sessionId: tab.sessionId, database: tab.database, affectedRows: r.data.affected_rows, execTimeMs: 0 }) } catch { /* ignore */ }
    invalidateTablesForDb(tab.sessionId!, tab.database!)
    void loadTables(tab.sessionId!, tab.database!)
    void loadData()
  }

  const requestDeleteRows = (rows: Record<string, unknown>[]) => {
    setDeleteRowsTarget(rows)
  }

  const confirmDeleteRows = () => {
    const rows = deleteRowsTarget!
    setDeleteRowsTarget(null)
    void handleDeleteRows(rows)
  }

  const handleLimitChange = (newLimit: number) => {
    setLimit(newLimit)
    if (result) void loadData(newLimit, undefined, undefined, undefined, true)
  }

  const handleApplyFilter = useCallback(() => {
    void loadDataRef.current(undefined, globalSearch, whereFilter, whereFilter, true)
  }, [whereFilter, globalSearch])

  // Picking a recent filter commits it immediately (same contract as Apply),
  // passing the picked value directly so no stale-state round-trip is needed.
  const handleSelectFilterHistory = useCallback((filter: string) => {
    setWhereFilter(filter)
    void loadDataRef.current(undefined, globalSearch, filter, filter, true)
  }, [globalSearch])

  const handleClearFilter = () => {
    setWhereFilter('')
    setAppliedWhere('')
    void loadData(undefined, globalSearch, '', undefined, true)
  }

  const dismissWhereFilter = useCallback(() => {
    setShowFilterBar(false)
    if (!whereFilter && !appliedWhere) return
    setWhereFilter('')
    setAppliedWhere('')
    void loadDataRef.current(undefined, globalSearch, '', undefined, true)
  }, [whereFilter, appliedWhere, globalSearch])

  const handleClearSearch = () => {
    setGlobalSearch('')
    // The debounce useEffect will trigger loadData with empty search
  }

  const handleFilterWordWrapChange = useCallback(() => {
    setFilterWordWrap(wrap => {
      const next = !wrap
      localStorage.setItem(KEY_FILTER_WORD_WRAP, String(next))
      return next
    })
  }, [])

  // Stable ref so the CodeMirror keymap extension never needs to be recreated
  const applyFilterRef = useRef(handleApplyFilter)
  applyFilterRef.current = handleApplyFilter
  const dismissFilterRef = useRef(dismissWhereFilter)
  dismissFilterRef.current = dismissWhereFilter

  // SQL keywords/operators for the filter bar (no schema — we handle columns separately below)
  const filterSqlExtension = useMemo(() => sql({ dialect: MySQL }), [])

  // Column name completions registered directly on the MySQL language so they
  // merge with keyword completions rather than replacing them
  const filterColumnCompletionExtension = useMemo(() => {
    const options = columns.map(c => ({ label: c.name, type: 'property' as const, boost: 99 }))
    return MySQL.language.data.of({
      autocomplete: (context: CompletionContext): CompletionResult | null => {
        const word = context.matchBefore(/\w+/)
        if (!word && !context.explicit) return null
        return { from: word ? word.from : context.pos, options, validFor: /^\w*$/ }
      },
    })
  }, [columns])

  // Function completions for the filter bar (both built-in and user-defined)
  const filterFunctionCompletionExtension = useMemo(() => {
    const udfOptions = functions.map(name => ({
      label: name,
      type: 'function' as const,
      apply: `${name}(`,
      boost: 80,
    }))
    return MySQL.language.data.of({
      autocomplete: (context: CompletionContext): CompletionResult | null => {
        const word = context.matchBefore(/\w+/)
        if (!word && !context.explicit) return null
        return {
          from: word ? word.from : context.pos,
          options: [...udfOptions, ...MYSQL_BUILTIN_OPTIONS],
          validFor: /^\w*$/,
        }
      },
    })
  }, [functions])

  const filterWrapExtension = useMemo(() => EditorView.lineWrapping, [])
  // CodeMirror's base theme rings a focused editor with `1px dotted #212121`
  // (`@codemirror/view` baseTheme). The filter's container already draws the
  // focus state — 2px brand ring plus a brand border on :focus-within — and the
  // dark dots sit exactly on that blue border, which reads as a perforated edge.
  // Prec.highest so the rule cannot lose to the base theme on extension order.
  const filterFocusOutlineExtension = useMemo(() => Prec.highest(EditorView.theme({
    '&.cm-focused': { outline: 'none' },
  })), [])
  const filterVerticalCenterExtension = useMemo(() => EditorView.theme({
    '&': { minHeight: '32px' },
    '.cm-scroller': { lineHeight: '20px' },
    '.cm-content': { padding: '6px 0', minHeight: '32px' },
    '.cm-line': { padding: '0 8px', lineHeight: '20px' },
    '.cm-placeholder': { lineHeight: '20px' },
  }), [])
  const filterTooltipExtensions = useMemo((): Extension[] =>
    [tooltips({ parent: document.body })],
  [])
  const filterKeymapExtension = useMemo(() =>
    Prec.highest(keymap.of([
      { key: 'Mod-Enter', run: () => { applyFilterRef.current(); return true } },
    ])),
  [])
  // Lowest precedence lets autocomplete consume Escape first when its menu is
  // open. While a dialog is open, Escape belongs to the dialog: the filter
  // editor can still be the focused element for the frame before the lazily
  // loaded export modal takes focus, and clearing the filter there made closing
  // the export discard the query.
  const filterEscapeExtension = useMemo(() =>
    Prec.lowest(keymap.of([
      { key: 'Escape', run: () => {
        if (isOverlayDialogOpen()) return false
        dismissFilterRef.current()
        return true
      } },
    ])),
  [])
  const filterExtensions = useMemo(
    () => filterWordWrap
      ? [filterSqlExtension, filterColumnCompletionExtension, filterFunctionCompletionExtension, filterWrapExtension, filterFocusOutlineExtension, filterVerticalCenterExtension, filterKeymapExtension, filterEscapeExtension, filterTooltipExtensions]
      : [filterSqlExtension, filterColumnCompletionExtension, filterFunctionCompletionExtension, filterFocusOutlineExtension, filterVerticalCenterExtension, filterKeymapExtension, filterEscapeExtension, filterTooltipExtensions],
    [
      filterWordWrap,
      filterSqlExtension,
      filterColumnCompletionExtension,
      filterFunctionCompletionExtension,
      filterWrapExtension,
      filterFocusOutlineExtension,
      filterVerticalCenterExtension,
      filterKeymapExtension,
      filterEscapeExtension,
      filterTooltipExtensions,
    ]
  )

  return (
    <div className="flex flex-col h-full min-h-0">
      {/* Toolbar */}
      <div className="select-none border-b border-surface-800 bg-surface-900">
        <div className="flex flex-wrap items-center gap-2 px-3 py-1.5">
          {/* The toolbar is chrome and stays unselectable, but this caption is the
              table's identity: double-clicking it must still select the name so it
              can be copied. */}
          <span className="text-xs text-muted min-w-0 truncate max-w-full select-text" title={`${tab.database}.${tab.table}`}>{tab.database}.{tab.table}</span>

          {/* View toggle */}
          <div className="relative flex rounded-md overflow-hidden border border-surface-700 bg-surface-800">
            <button
              type="button"
              className={`relative z-10 px-2.5 py-0.5 text-xs transition-colors focus:outline-none focus-visible:ring-inset focus-visible:ring-2 focus-visible:ring-brand-400 ${view === 'schema' ? 'text-white' : 'text-muted hover:text-slate-200'}`}
              onClick={() => setView('schema')}
            >
              {view === 'schema' && <m.span layoutId={`table-view-${tab.id}`} className="absolute inset-0 -z-10 bg-brand-600" transition={surfaceTransition} />}
              Schema
            </button>
            <button
              type="button"
              className={`relative z-10 px-2.5 py-0.5 text-xs transition-colors focus:outline-none focus-visible:ring-inset focus-visible:ring-2 focus-visible:ring-brand-400 ${view === 'data' ? 'text-white' : 'text-muted hover:text-slate-200'}`}
              onClick={() => setView('data')}
            >
              {view === 'data' && <m.span layoutId={`table-view-${tab.id}`} className="absolute inset-0 -z-10 bg-brand-600" transition={surfaceTransition} />}
              Data
            </button>
          </div>

          <div className="flex-1 min-w-4" />

          {/* Global search input — shown in data view */}
          {view === 'data' && (
            <div className="lagun-table-search relative flex h-7 w-52 max-w-full items-center rounded-md border border-surface-700 bg-surface-950 focus-within:border-brand-400">
              <Search size={14} className="pointer-events-none absolute left-2 text-muted" aria-hidden="true" />
              <input
                type="text"
                value={globalSearch}
                onChange={e => setGlobalSearch(e.target.value)}
                onKeyDown={e => {
                  if (e.key === 'Enter') {
                    e.preventDefault()
                    if (isImeComposing(e)) return
                    if (globalSearchTimerRef.current !== null) {
                      window.clearTimeout(globalSearchTimerRef.current)
                      globalSearchTimerRef.current = null
                    }
                    void loadDataRef.current(undefined, globalSearch, appliedWhereRef.current, undefined, true)
                    return
                  }
                  if (e.key !== 'Escape') return
                  e.preventDefault()
                  if (globalSearch) handleClearSearch()
                  e.currentTarget.blur()
                }}
                placeholder="Search all columns…"
                aria-label="Search all columns"
                className="h-full w-full min-w-0 rounded-md bg-transparent pl-7 pr-7 text-xs text-slate-200 placeholder:text-muted focus:outline-none"
              />
              {globalSearch && (
                <button
                  type="button"
                  onClick={handleClearSearch}
                  className="absolute right-1 flex h-5 w-5 items-center justify-center rounded text-muted hover:bg-surface-800 hover:text-slate-200 focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400"
                  aria-label="Clear column search"
                >
                  <X size={12} />
                </button>
              )}
            </div>
          )}

          {view === 'data' && (
            <button
              type="button"
              onClick={() => setShowImport(true)}
              className="flex items-center gap-1 px-2 py-0.5 text-xs rounded-md text-muted hover:text-slate-300 transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400"
              title="Import data"
            >
              <Upload size={14} /> Import
            </button>
          )}
          {view === 'data' && result && !result.error && (
            <button
              type="button"
              onClick={() => {
                if (selectedRows.length > 0) {
                  const selected = gridRef.current?.getSelectedData()
                  setDataExportContext({
                    rowsOverride: selected && selected.rows.length > 0
                      ? selected
                      : buildSelectedRowsExportData(result, selectedRows, columns),
                    rowsOverrideLabel: 'selected rows',
                  })
                  return
                }
                setDataExportContext({
                  rowsOverride: buildTableDataExportData(result, gridRef.current, columns),
                })
              }}
              className="flex items-center gap-1 px-2 py-0.5 text-xs rounded-md text-muted hover:text-slate-300 transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400"
              title="Export data"
            >
              <Download size={14} /> Export
            </button>
          )}
          {view === 'data' && (
            <Tooltip label={refreshing ? 'Refreshing data' : 'Refresh data'}>
            <button
              type="button"
              onClick={() => { setPendingChanges(new Map()); setInsertDrafts(new Map()); setInsertDraftAnchors(new Map()); void loadData() }}
              aria-label={refreshing ? 'Refreshing data' : 'Refresh data'}
              disabled={initialLoading || refreshing}
              className={`lagun-hit-target rounded-md focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400 disabled:cursor-wait ${refreshing ? 'text-muted' : 'text-muted hover:text-slate-200'}`}
            >
              <RefreshIcon refreshing={refreshing} size={14} />
            </button>
            </Tooltip>
          )}
        </div>

        {/* Data actions rail: editing, filtering and result affordances stay
            together instead of competing with search and import/export. */}
        {view === 'data' && (
          <div className="flex flex-wrap items-center gap-2 border-t border-surface-800 px-3 py-1.5">
            <button
              type="button"
              onClick={handleCreateEmptyRow}
              disabled={!(columns.length > 0 && !initialLoading && !refreshing)}
              title="Add a row to insert"
              className="flex items-center gap-1 px-2 py-0.5 text-xs rounded-md transition-colors text-muted hover:text-slate-200 focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400 disabled:opacity-40 disabled:cursor-not-allowed disabled:hover:text-muted"
            >
              <Plus size={14} aria-hidden="true" />
              Add row
            </button>
            <button
              type="button"
              onClick={() => requestDeleteRows(selectedRows.filter(row => !row.__lagun_insertDraft))}
              disabled={!(columns.length > 0 && !initialLoading && !refreshing) || selectedRows.every(row => row.__lagun_insertDraft)}
              title={
                selectedRows.some(row => !row.__lagun_insertDraft)
                  ? `Delete ${formatRowCount(selectedRows.filter(row => !row.__lagun_insertDraft).length)}`
                  : 'Select rows to delete'
              }
              className="flex items-center gap-1 px-2 py-0.5 text-xs rounded-md transition-colors text-muted hover:text-red-400 focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400 disabled:opacity-40 disabled:cursor-not-allowed disabled:hover:text-muted"
            >
              <Trash2 size={14} aria-hidden="true" />
              Delete{selectedRows.some(row => !row.__lagun_insertDraft) ? ` ${selectedRows.filter(row => !row.__lagun_insertDraft).length}` : ''}
            </button>

            <span className="mx-0.5 h-4 w-px bg-surface-700" aria-hidden="true" />

            <button
              type="button"
              onClick={() => setShowFilterBar(v => !v)}
              className={`flex items-center gap-1 px-2 py-0.5 text-xs rounded-md transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400 ${showFilterBar || appliedWhere ? 'text-brand-400 bg-brand-950 border border-brand-800' : 'text-muted hover:text-slate-300'}`}
              title="Toggle WHERE filter"
            >
              <Filter size={14} />
              {appliedWhere ? 'Filtered' : 'Filter'}
            </button>

            {result && result.columns.length > 0 && (
              <div className="relative" ref={colPickerRef}>
                <button
                  type="button"
                  onClick={() => setShowColPicker(v => !v)}
                  className={`flex items-center gap-1 px-2 py-0.5 text-xs rounded-md transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400 ${
                    hiddenColumns.size > 0
                      ? 'text-brand-400 bg-brand-950 border border-brand-800'
                      : 'text-muted hover:text-slate-300'
                  }`}
                  title="Select visible columns"
                >
                  <Eye size={14} />
                  Columns{hiddenColumns.size > 0 ? ` (${result.columns.length - hiddenColumns.size}/${result.columns.length})` : ''}
                </button>
                <AnimatePresence>
                {showColPicker && (
                  <m.div initial={{ opacity: 0, y: -motionDistance.surface, scale: 0.92 }} animate={{ opacity: 1, y: 0, scale: 1, transition: surfaceTransition }} exit={{ opacity: 0, y: -motionDistance.subtle, scale: 0.94, transition: exitTransition }} className="absolute right-0 top-full z-popover mt-1 flex w-52 flex-col rounded-lg border border-surface-700 bg-surface-900 shadow-lg">
                    <div className="px-2 pt-2 pb-1">
                      <input
                        type="text"
                        ref={colSearchRef}
                        value={colSearch}
                        onChange={e => setColSearch(e.target.value)}
                        placeholder="Filter columns…"
                        className="lagun-field w-full bg-surface-800 border border-surface-700 rounded-md px-2 py-0.5 text-xs text-slate-300 placeholder-muted focus:outline-none focus:ring-2 focus:ring-brand-400 focus:border-brand-400"
                      />
                    </div>
                    <label className="flex items-center gap-2 px-3 py-1 hover:bg-surface-800 cursor-pointer border-b border-surface-700">
                      <input
                        type="checkbox"
                        checked={hiddenColumns.size === 0}
                        onChange={e => setHiddenColumns(e.target.checked ? new Set() : new Set(result.columns))}
                        className="accent-brand-500 focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400"
                      />
                      <span className="text-xs text-slate-200 font-semibold">All</span>
                    </label>
                    <div className="max-h-60 overflow-y-auto">
                      {(sortColsAlpha ? result.columns.toSorted((a, b) => a.localeCompare(b)) : result.columns)
                        .filter(col => !colSearch || col.toLowerCase().includes(colSearch.toLowerCase()))
                        .map(col => (
                          <label key={col} className="flex items-center gap-2 px-3 py-1 hover:bg-surface-800 cursor-pointer">
                            <input
                              type="checkbox"
                              checked={!hiddenColumns.has(col)}
                              onChange={e => {
                                setHiddenColumns(prev => {
                                  const next = new Set(prev)
                                  if (e.target.checked) next.delete(col)
                                  else next.add(col)
                                  return next
                                })
                              }}
                              className="accent-brand-500 focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400"
                            />
                            <span className="text-xs text-slate-300 font-mono truncate" title={col}>{col}</span>
                          </label>
                        ))}
                    </div>
                    <label className="flex items-center gap-2 px-3 py-1.5 hover:bg-surface-800 cursor-pointer border-t border-surface-700">
                      <input
                        type="checkbox"
                        checked={sortColsAlpha}
                        onChange={e => setSortColsAlpha(e.target.checked)}
                        className="accent-brand-500 focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400"
                      />
                      <span className="text-xs text-muted">Sort alphabetically</span>
                    </label>
                  </m.div>
                )}
                </AnimatePresence>
              </div>
            )}

            {result && !result.error && result.columns.length > 0 && (
              <button
                type="button"
                onClick={() => gridRef.current?.clearSort()}
                disabled={!dataSortActive}
                className={`flex items-center gap-1 px-2 py-0.5 text-xs rounded-md transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400 disabled:cursor-default ${
                  dataSortActive
                    ? 'text-brand-400 bg-brand-950 border border-brand-800 hover:text-brand-300'
                    : 'text-muted'
                }`}
                title="Clear data sorting"
              >
                <ArrowUpDown size={14} /> Clear Sort
              </button>
            )}

            <div className="flex-1 min-w-4" />

            <m.div
              key={`data-limit-${limit}`}
              initial={{ scale: 0.94, y: 2 }}
              animate={{ scale: 1, y: 0 }}
              whileHover={{ scale: 1.025 }}
              whileTap={{ scale: 0.96 }}
              transition={surfaceTransition}
              className="flex items-center gap-1 text-xs text-muted rounded-md"
            >
              <span>Limit</span>
              <LimitSelect value={limit} options={LIMIT_OPTIONS} onChange={handleLimitChange} />
            </m.div>
          </div>
        )}
      </div>

      {/* WHERE filter bar */}
      <AnimatePresence initial={false}>
      {view === 'data' && showFilterBar && (
        <m.div initial={{ opacity: 0 }} animate={{ opacity: 1, transition: surfaceTransition }} exit={{ opacity: 0, transition: exitTransition }} className="overflow-hidden border-b border-surface-700 bg-surface-900">
        <div className="flex items-center flex-wrap gap-2 px-3 py-1.5">
          <span className="inline-flex h-[34px] self-start items-center text-xs leading-none text-muted font-mono shrink-0">WHERE</span>
          <FilterHistoryDropdown history={filterHistory} activeFilter={appliedWhere} onSelect={handleSelectFilterHistory} />
          <div className="flex-1 min-w-[220px] rounded-md overflow-visible border border-surface-700 focus-within:ring-2 focus-within:ring-brand-400 focus-within:border-brand-400">
            <ReactCodeMirror
              value={whereFilter}
              onChange={val => {
                setWhereFilter(val)
                if (!val.trim() && appliedWhere) {
                  setAppliedWhere('')
                  void loadData(undefined, globalSearch, '', undefined, true)
                }
              }}
              extensions={filterExtensions}
              theme={oneDark}
              minHeight="32px"
              maxHeight="96px"
              placeholder="e.g. id = 5 AND name LIKE 'John%'"
              basicSetup={{
                lineNumbers: false,
                foldGutter: false,
                highlightActiveLine: false,
                autocompletion: true,
              }}
            />
          </div>
          <div className="flex items-center gap-1.5 shrink-0">
            <Button
              variant="icon"
              size="sm"
              onClick={handleFilterWordWrapChange}
              aria-pressed={filterWordWrap}
              aria-label="Toggle WHERE filter word wrap"
              title={filterWordWrap ? 'Disable WHERE filter word wrap' : 'Enable WHERE filter word wrap'}
            >
              <WrapText size={14} />
            </Button>
            <kbd className="hidden sm:inline-flex items-center px-1.5 py-0.5 text-[10px] font-mono text-muted bg-surface-800 border border-surface-700 rounded">
              {isMac ? '⌘↵' : 'Ctrl+↵'}
            </kbd>
            <button
              type="button"
              onClick={handleApplyFilter}
              className="px-2.5 py-0.5 text-xs font-medium bg-brand-600 hover:bg-brand-700 text-white rounded-md transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400"
            >
              Apply
            </button>
          </div>
          {appliedWhere && (
            <button
              type="button"
              onClick={handleClearFilter}
              className="px-2 py-0.5 text-xs rounded-md text-muted hover:text-slate-300 transition-colors shrink-0 focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-400"
            >
              Clear
            </button>
          )}
        </div>
        </m.div>
      )}
      </AnimatePresence>

      {view === 'data' && !initialLoading && columns.length > 0 && uniqueRowKeyColumns.length === 0 && (
        <div
          role="note"
          className="border-b border-amber-900/40 bg-amber-950/20 px-3 py-1.5 text-xs text-amber-300"
        >
          Rows are matched by every column because this table has no primary key
          or NOT NULL unique key. Each edit or delete changes at most one row.
          Add a key for exact row targeting.
        </div>
      )}

      {/* Content */}
      <m.div
        initial={false}
        animate={{ opacity: active ? 1 : 0 }}
        transition={active ? surfaceTransition : exitTransition}
        className="relative flex-1 overflow-hidden min-h-0"
      >
        {schemaVisited && tab.database && tab.table && (
            <m.div
            initial={false}
            animate={{
              opacity: view === 'schema' ? 1 : 0,
              transition: view === 'schema' ? surfaceTransition : exitTransition,
            }}
            className={`lagun-view-panel absolute inset-0 ${view === 'schema' ? 'pointer-events-auto' : 'pointer-events-none'}`}
            aria-hidden={view !== 'schema' || undefined}
            onAnimationStart={() => markPanelAnimating(schemaPanelRef.current, true)}
            onAnimationComplete={() => markPanelAnimating(schemaPanelRef.current, false)}
            ref={node => { schemaPanelRef.current = node }}
          >
            <Suspense fallback={<LoadingState label={`Preparing schema for ${tab.table}…`} />}>
              <TableSchemaView
                sessionId={tab.sessionId}
                database={tab.database}
                table={tab.table}
                refreshTrigger={schemaRefreshTrigger}
              />
            </Suspense>
          </m.div>
        )}
        {dataVisited && (
            <m.div
            initial={false}
            animate={{
              opacity: view === 'data' ? 1 : 0,
              transition: view === 'data' ? surfaceTransition : exitTransition,
            }}
            className={`lagun-view-panel absolute inset-0 ${view === 'data' ? 'pointer-events-auto' : 'pointer-events-none'}`}
            aria-hidden={view !== 'data' || undefined}
            onAnimationStart={() => markPanelAnimating(dataPanelRef.current, true)}
            onAnimationComplete={() => markPanelAnimating(dataPanelRef.current, false)}
            ref={node => { dataPanelRef.current = node }}
          >
          {
          initialLoading ? (
            <LoadingState label={`Loading rows from ${tab.table}…`} />
          ) : result ? (
          <Suspense fallback={<LoadingState label="Preparing data grid…" />}>
            <div className={`relative h-full lagun-grid-surface${refreshing ? ' lagun-grid-searching' : ''}`} aria-busy={refreshing}>
            <ResultGrid
                ref={gridRef}
                result={result}
                editable={columns.length > 0 && !initialLoading && !refreshing}
                primaryKeyColumns={rowKeyColumns}
                includeRowIndexInId={uniqueRowKeyColumns.length === 0}
                onCellEdit={handleCellEdit}
                onDeleteRows={requestDeleteRows}
                onDuplicateRow={handleDuplicateRow}
                onCreateEmptyRow={handleCreateEmptyRow}
                selectable={true}
                onSelectionChange={setSelectedRows}
                columns={columns}
                hiddenColumns={hiddenColumns}
                pendingChanges={pendingChanges}
                insertDrafts={insertDrafts}
                insertDraftAnchors={insertDraftAnchors}
              onSortActiveChange={setDataSortActive}
            />
            <AnimatePresence>
            {refreshing && (
              <div className="absolute inset-0 z-10 cursor-progress" aria-live="polite" aria-label="Refreshing data">
                <Progress label="Searching rows" className="!h-0.5 !rounded-none" />
                <div className="absolute right-0 top-0.5 rounded-bl-md border-b border-l border-surface-700 bg-surface-900 px-3 py-1.5 text-xs text-muted">
                  Searching…
                </div>
              </div>
            )}
            </AnimatePresence>
            </div>
          </Suspense>
          ) : (
            <div className="flex h-full items-center justify-center text-pretty text-sm text-muted">
              No data loaded
            </div>
          )
          }
          </m.div>
        )}
        <TransitionVeil active={viewHandoff} label="Switching view" />
      </m.div>

      <AnimatePresence initial={false}>
      {view === 'data' && (pendingChanges.size > 0 || insertDrafts.size > 0) && (
        <m.div
          key="staged-changes"
          ref={stagedBarRef}
          initial={{ gridTemplateRows: reduceMotion ? '1fr' : '0fr', opacity: 0 }}
          animate="open"
          exit="closed"
          variants={{
            open: { gridTemplateRows: '1fr', opacity: 1 },
            closed: { gridTemplateRows: reduceMotion ? '1fr' : '0fr', opacity: 0, transition: { duration: motionDuration.instant, ease: motionEase.exit } },
          }}
          transition={{ duration: motionDuration.micro, ease: motionEase.move }}
          onAnimationStart={state => { if (stagedBarRef.current) stagedBarRef.current.inert = state === 'closed' }}
          className="grid shrink-0"
        >
          <div className="min-h-0 overflow-hidden">
        <div className="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-2 border-t border-surface-700 bg-surface-900 px-3 py-2">
          <div className="flex flex-1 items-center gap-2 text-xs" role="status">
            <PencilLine size={14} className="shrink-0 text-brand-400" aria-hidden="true" />
            <span className="font-medium text-slate-200">{formatRowCount(pendingChanges.size + insertDrafts.size)} staged</span>
            <span className="hidden text-muted sm:inline">Not saved to database</span>
          </div>
          <div className="flex items-center gap-2">
            <Button variant="ghost" size="sm" onClick={handleDiscardChanges}>
              <Undo2 size={13} aria-hidden="true" /> Discard
            </Button>
            <Button variant="primary" size="sm" onClick={() => setShowChangeReview(true)}>
              <Check size={13} aria-hidden="true" /> Apply ({pendingChanges.size + insertDrafts.size})
            </Button>
          </div>
        </div>
          </div>
        </m.div>
      )}
      </AnimatePresence>

      {statusMsg && (
        <div className="border-t border-surface-800 bg-surface-900 px-3 py-1.5 motion-safe:animate-[lagun-fade-in_var(--motion-duration-surface)_ease-out]">
          <p className="text-xs font-mono text-muted break-all">{statusMsg}</p>
        </div>
      )}

      {view === 'data' && result && (
        <div className="flex items-center border-t border-surface-800">
          <div className="flex-1 min-w-0">
            <ResultToolbar result={result} running={false} />
          </div>
        </div>
      )}

      <Suspense fallback={null}>
        {dataExportEverOpened && (
          <ExportDialog
            open={dataExportContext !== null && !!tab.database && !!tab.table}
            onClose={() => setDataExportContext(null)}
            sessionId={tab.sessionId}
            database={tab.database ?? ''}
            table={tab.table ?? ''}
            rowsOverride={dataExportContext?.rowsOverride}
            rowsOverrideLabel={dataExportContext?.rowsOverrideLabel ?? 'displayed rows'}
            pkColumnsForSql={pkColumns}
          />
        )}
      </Suspense>

      <Suspense fallback={null}>
        {importDialogEverOpened && (
          <ImportDialog
            open={showImport && !!tab.database}
            onClose={() => setShowImport(false)}
            sessionId={tab.sessionId}
            database={tab.database ?? ''}
            table={tab.table}
            onImportComplete={() => { void loadData() }}
          />
        )}
      </Suspense>
      <ConfirmDialog
        open={deleteRowsTarget !== null}
        title={deleteRowsTarget?.length === 1 ? 'Delete Row' : 'Delete Rows'}
        message={deleteRowsTarget?.length === 1
          ? 'Delete this row permanently? This action cannot be undone.'
          : `Delete ${deleteRowsTarget?.length ?? 0} rows permanently? This action cannot be undone.`}
        confirmLabel={deleteRowsTarget?.length === 1 ? 'Delete Row' : 'Delete Rows'}
        danger
        onConfirm={confirmDeleteRows}
        onClose={() => setDeleteRowsTarget(null)}
      />
      <Modal
        open={showChangeReview}
        onClose={() => setShowChangeReview(false)}
        title="Review Staged Changes"
        motionPreset="subtle"
        footer={(
          <>
            <Button variant="ghost" onClick={() => setShowChangeReview(false)}>Cancel</Button>
            <Button variant="primary" onClick={confirmApplyChanges}>Apply Changes</Button>
          </>
        )}
      >
        <div className="space-y-4 text-sm text-slate-300">
          <p>Changes run one row at a time. Lagun stops at first failed row; already applied rows remain changed.</p>
          <dl className="grid grid-cols-2 gap-2 rounded-lg border border-surface-700 bg-surface-800 p-3 text-xs">
            <div><dt className="text-muted">Rows to update</dt><dd className="mt-1 font-mono text-slate-100">{pendingChanges.size}</dd></div>
            <div><dt className="text-muted">Rows to insert</dt><dd className="mt-1 font-mono text-slate-100">{insertDrafts.size}</dd></div>
          </dl>
          {pendingChanges.size > 0 && (
            <div>
              <Label as="p" className="mb-2">Changed columns</Label>
              <div className="flex flex-wrap gap-1.5">
                {[...new Set([...pendingChanges.values()].flatMap(change => Object.keys(change.changes)))].map(column => (
                  <span key={column} className="rounded border border-surface-700 bg-surface-800 px-2 py-1 font-mono text-xs text-slate-200">{column}</span>
                ))}
              </div>
            </div>
          )}
          <p className="rounded-lg border border-amber-800/70 bg-amber-950/40 px-3 py-2 text-xs text-amber-200">Review complete before applying. This action cannot be automatically undone.</p>
        </div>
      </Modal>
    </div>
  )
}
