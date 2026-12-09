/**
 * E2E: Create a table from the schema context menu, then verify the real
 * columns through the API.
 */
import { test, expect } from '../fixtures'

test('creates a table from the schema menu and shows it in the tree', async ({ page, sessionId }) => {
  await page.goto('/')
  await page.locator('span.text-xs.truncate', { hasText: 'E2E Test Session' }).click()

  const databaseButton = page.locator('button[title="e2e_test"]')
  await databaseButton.click()
  await databaseButton.click({ button: 'right' })

  await page.getByRole('menuitem', { name: 'Create Table' }).click()
  const dialog = page.getByRole('dialog', { name: 'Create Table in e2e_test' })
  await expect(dialog).toBeVisible()

  await dialog.getByLabel('Table Name').fill('e2e_widgets')
  await dialog.getByRole('button', { name: 'Add Column' }).click()
  const columnNames = dialog.locator('input[placeholder="column_name"]')
  await columnNames.nth(1).fill('label')

  await dialog.getByRole('button', { name: 'Create Table', exact: true }).click()
  await expect(dialog).toBeHidden({ timeout: 10_000 })

  await expect(page.getByRole('button', { name: 'e2e_widgets', exact: true })).toBeVisible()
  const columnsResponse = await page.request.get(
    `/api/v1/sessions/${sessionId}/databases/e2e_test/tables/e2e_widgets/columns`
  )
  const columns = (await columnsResponse.json()) as Array<{
    name: string
    column_type: string
    is_primary_key: boolean
  }>
  expect(columns.map(column => column.name)).toEqual(['id', 'label'])
  expect(columns[0].is_primary_key).toBe(true)
  expect(columns[1].column_type).toContain('varchar(255)')
})
