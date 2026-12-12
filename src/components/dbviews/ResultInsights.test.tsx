import { beforeEach, expect, it } from 'vitest'
import { fireEvent, render, screen, within } from '@testing-library/react'
import { ResultInsights } from './ResultInsights'
import { INSIGHT_ROW_LIMIT, profileResult, resultFrequencies } from './resultInsightAnalysis'
import type { QueryResult } from '../../services/types'
import i18n from '../../i18n'
const result: QueryResult = { columns:[{ name:'id',type:'int' },{ name:'value',type:'any' }], rows:[[1,'0xff'],[2,'0xff'],[3,null],[4,''],[5,1],[6,'9007199254740993']], binaryCells:[[0,1]], truncated:true }
beforeEach(async () => { await i18n.changeLanguage('en') })
it('profiles only actual finite numbers and preserves binary/text/NULL/empty distinctions', () => {
  expect(profileResult(result)[1]).toMatchObject({ nulls:1, empty:1, binary:1, numbers:1, min:1, max:1 })
  const chart = resultFrequencies({rows:[[1],['1'],[null],['NULL'],['0xff'],['0xff']],binaryCells:[[4,0]]},0)
  expect(chart.skipped).toBe(1)
  expect(chart.items.map(item => item.label)).toEqual(expect.arrayContaining(['1','"1"','NULL','"NULL"','"0xff"']))
  const rows = Array.from({length:INSIGHT_ROW_LIMIT + 1},(_,i) => [i])
  expect(profileResult({ columns:[{name:'value',type:'int'}], rows })[0].max).toBe(INSIGHT_ROW_LIMIT - 1)
})
it('shows scope, renders transposed typed values and switches to an accessible frequency chart', () => {
  render(<ResultInsights result={result}/>)
  expect(screen.getByText(/not whole-table statistics/i)).toBeInTheDocument()
  fireEvent.click(screen.getByRole('button',{name:'Transpose'}))
  expect(screen.getByRole('columnheader',{name:'Row 1'})).toBeInTheDocument()
  expect(screen.getAllByText('"0xff"')).toHaveLength(2)
  expect(screen.getAllByText('HEX')).toHaveLength(1)
  expect(screen.getByText('"9007199254740993"')).toBeInTheDocument()
  fireEvent.click(screen.getByRole('button',{name:'Distribution'}))
  fireEvent.change(screen.getByLabelText('Distribution column'),{target:{value:'1'}})
  const chart = screen.getByRole('img',{name:'Value frequency chart'})
  expect(within(chart).getByText('"0xff"')).toBeInTheDocument()
  expect(screen.getByText(/1 binary, complex/)).toBeInTheDocument()
})
it('renders multi-series monochrome stepped bar, line, and pie charts without rainbow hex colors', () => {
  const analytics: QueryResult = {
    columns: [
      { name: 'region', type: 'text' },
      { name: 'gmv', type: 'numeric' },
      { name: 'orders', type: 'int' },
    ],
    rows: [
      ['us-east', 1200, 12],
      ['us-east', 800, 8],
      ['eu-west', 950, 10],
      ['ap-east', 600, 6],
    ],
  }
  const { container } = render(<ResultInsights result={analytics} />)
  fireEvent.click(screen.getByRole('button', { name: 'Distribution' }))

  // Bar chart with multi-Y series
  fireEvent.click(screen.getByTestId('insights-chart-type-bar'))
  const barChart = screen.getByTestId('insights-bar-chart')
  expect(barChart).toHaveAttribute('data-chart-monochrome', 'true')
  expect(within(barChart).getByText('us-east')).toBeInTheDocument()
  const seriesBars = barChart.querySelectorAll('.db-stepped-bar-fill')
  expect(seriesBars.length).toBeGreaterThanOrEqual(6)

  // Line chart
  fireEvent.click(screen.getByTestId('insights-chart-type-line'))
  const lineChart = screen.getByTestId('insights-line-chart')
  expect(lineChart).toHaveAttribute('data-chart-monochrome', 'true')
  const paths = [...lineChart.querySelectorAll('path')]
  expect(paths.length).toBeGreaterThanOrEqual(2)
  for (const p of paths) {
    expect(p.getAttribute('stroke')).toBe('var(--accent-primary)')
  }

  // Pie chart
  fireEvent.click(screen.getByTestId('insights-chart-type-pie'))
  const pieChart = screen.getByTestId('insights-pie-chart')
  expect(pieChart).toHaveAttribute('data-chart-monochrome', 'true')
  const slices = [...pieChart.querySelectorAll('path')]
  expect(slices.length).toBe(3)
  for (const s of slices) {
    expect(s.getAttribute('fill')).toBe('var(--accent-primary)')
  }

  // Ensure zero hardcoded rainbow hex colors in rendered chart subtree
  expect(container.innerHTML).not.toMatch(/#[0-9a-fA-F]{3,6}\b/)
})
