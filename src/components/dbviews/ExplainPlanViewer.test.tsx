import { describe, it, expect, beforeAll, vi } from 'vitest'
import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import i18n from '../../i18n'
import {
  ExplainPlanViewer,
  explainPlanToTableData,
  explainPlanToCsv,
  explainPlanToHtml,
} from './ExplainPlanViewer'
import type { ParsedExplainPlan } from './explainPlan'

const plan: ParsedExplainPlan = {
  databaseType: 'postgres',
  raw: [{ Plan: { 'Node Type': 'Seq Scan' } }],
  nodes: [
    {
      id: '0', title: 'Seq Scan on users', nodeType: 'Seq Scan', relation: 'users',
      cost: '0..25.5', rows: '1200', details: ['Filter: (id = 1)'],
      children: [
        { id: '0.0', title: 'Index Scan on orders', nodeType: 'Index Scan', relation: 'orders', index: 'orders_pkey', cost: '8.3', rows: '1', details: [], children: [] },
      ],
    },
  ],
}

const wrap = (ui: React.ReactNode) => render(<LanguageProvider>{ui}</LanguageProvider>)

describe('ExplainPlanViewer', () => {
  beforeAll(async () => { await i18n.changeLanguage('en') })

  it('makes truncation or an unrecognized format explicit without hiding the raw result', () => {
    wrap(<ExplainPlanViewer plan={{ ...plan, incomplete: true }}/>)
    expect(screen.getByRole('alert')).toHaveTextContent(/incomplete/i)
    fireEvent.click(screen.getByTestId('explain-view-json'))
    expect(screen.getByTestId('explain-json')).toHaveTextContent('Seq Scan')
  })

  it('renders the tree view by default showing node titles', () => {
    wrap(<ExplainPlanViewer plan={plan} />)
    expect(screen.getByText('Seq Scan on users')).toBeInTheDocument()
    expect(screen.getByText('Index Scan on orders')).toBeInTheDocument()
  })

  it('shows a loading state when loading', () => {
    wrap(<ExplainPlanViewer loading />)
    expect(screen.getByText(i18n.t('explain.running'))).toBeInTheDocument()
  })

  it('shows the error message when given an error', () => {
    wrap(<ExplainPlanViewer error="boom" />)
    expect(screen.getByText('boom')).toBeInTheDocument()
  })

  it('switches to JSON view and renders the raw plan json', () => {
    wrap(<ExplainPlanViewer plan={plan} />)
    fireEvent.click(screen.getByTestId('explain-view-json'))
    // The raw JSON contains the node type key.
    expect(screen.getByTestId('explain-json').textContent).toContain('Seq Scan')
  })

  it('switches to summary (table) view listing relation and index', () => {
    wrap(<ExplainPlanViewer plan={plan} />)
    fireEvent.click(screen.getByTestId('explain-view-summary'))
    expect(screen.getByText('orders_pkey')).toBeInTheDocument()
  })

  it('copies raw JSON, preserves Locate source SQL, and formats CSV/HTML/table exports', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true })
    const onLocateSource = vi.fn()
    wrap(<ExplainPlanViewer plan={plan} sourceSql="SELECT * FROM users" onLocateSource={onLocateSource} />)

    fireEvent.click(screen.getByRole('button', { name: 'Locate source SQL' }))
    expect(onLocateSource).toHaveBeenCalledTimes(1)

    fireEvent.click(screen.getByTestId('explain-copy-json'))
    await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1))
    expect(writeText.mock.calls[0][0]).toContain('Seq Scan')

    fireEvent.click(screen.getByRole('button', { name: 'Export plan' }))
    expect(screen.getByRole('menuitem', { name: 'Export JSON' })).toBeInTheDocument()
    expect(screen.getByRole('menuitem', { name: 'Export CSV' })).toBeInTheDocument()
    expect(screen.getByRole('menuitem', { name: 'Export HTML' })).toBeInTheDocument()
    expect(screen.getByRole('menuitem', { name: 'Export XLSX' })).toBeInTheDocument()

    const tbl = explainPlanToTableData(plan)
    expect(tbl.rows).toHaveLength(2)
    expect(tbl.rows[1]).toContain('orders_pkey')
    expect(explainPlanToCsv(plan)).toContain('Seq Scan,users')
    expect(explainPlanToHtml(plan, 'SELECT * FROM users')).toContain('<title>EXPLAIN Plan (POSTGRES)</title>')
  })
})
