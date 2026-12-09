/**
 * Shared fixtures and helpers for Playwright e2e tests.
 *
 * Assumes the following are already running before tests start:
 *   - MySQL on E2E_MYSQL_PORT (default 3307) with user/pass/db = dev/dev/dev
 *   - lagun serve on http://127.0.0.1:8080
 *
 * Set environment variables to override:
 *   E2E_MYSQL_HOST, E2E_MYSQL_PORT, E2E_MYSQL_USER, E2E_MYSQL_PASS
 */
import { test as base, expect, type Page } from './coverage-fixture'
import type { Locator } from '@playwright/test'

export const E2E_HOST = process.env.E2E_MYSQL_HOST ?? '127.0.0.1'
export const E2E_PORT = parseInt(process.env.E2E_MYSQL_PORT ?? '3306')
export const E2E_USER = process.env.E2E_MYSQL_USER ?? 'dev'
export const E2E_PASS = process.env.E2E_MYSQL_PASS ?? 'dev'
/** CodeMirror binds Cmd-Enter on macOS and Ctrl-Enter elsewhere. */
export const runShortcut = process.platform === 'darwin' ? 'Meta+Enter' : 'Control+Enter'
/** Use center rows: selection checkboxes live in AG Grid's pinned-left container. */
export function dataGridRows(page: Page) {
  return page.locator('.ag-center-cols-container .ag-row')
}

/** Replace text after the grid finishes positioning the inline editor's caret. */
export async function replaceInlineCellText(editor: Locator, value: string) {
  await expect(editor).toBeFocused()
  // ResultGrid's onCellEditingStarted queues placeInlineEditorCaretAtEnd inside
  // requestAnimationFrame. Waiting two animation frames after focus ensures
  // that caret collapse has already fired before Playwright's fill() selects
  // and replaces the text.
  await editor.evaluate(() => new Promise<void>(resolve =>
    requestAnimationFrame(() => requestAnimationFrame(() => resolve()))
  ))
  await expect.poll(() => editor.evaluate(element => {
    const input = element as HTMLInputElement
    return input.selectionStart === input.value.length && input.selectionEnd === input.value.length
  })).toBe(true)
  await editor.fill(value)
  await expect(editor).toHaveValue(value)
}

/** Create a session via the API and return its ID. */
export async function createTestSession(page: Page): Promise<string> {
  // A run that dies mid-way leaves its session behind, and two rows with the
  // same name make openSessionQueryTab's text locator ambiguous (a strict-mode
  // violation that fails every spec using it). Drop leftovers of this name first
  // so a run only ever sees the session it created.
  const existing = await page.request.get('/api/v1/sessions')
  if (existing.ok()) {
    for (const session of (await existing.json()) as Array<{ id: string; name: string }>) {
      if (session.name === 'E2E Test Session') {
        await page.request.delete(`/api/v1/sessions/${session.id}`)
      }
    }
  }
  const res = await page.request.post('/api/v1/sessions', {
    data: {
      name: 'E2E Test Session',
      host: E2E_HOST,
      port: E2E_PORT,
      username: E2E_USER,
      password: E2E_PASS,
    },
  })
  if (!res.ok()) throw new Error(`create session failed: ${await res.text()}`)
  const session = await res.json()
  expect(session.id).toBeTruthy()
  return session.id
}

/** Delete a session via the API. */
export async function deleteTestSession(page: Page, sessionId: string) {
  await page.request.delete(`/api/v1/sessions/${sessionId}`)
}

/** Run a setup query and fail the fixture if the database rejected it. */
async function setupQuery(page: Page, sessionId: string, sql: string) {
  const response = await page.request.post(`/api/v1/sessions/${sessionId}/query`, {
    data: { sql },
  })
  if (!response.ok()) {
    throw new Error(`setup query failed: ${await response.text()}`)
  }
  const body = await response.json()
  if (body.error) throw new Error(`setup query failed: ${body.error}`)
}

/** Seed the e2e_test database with a `products` table. */
export async function seedDatabase(page: Page, sessionId: string) {
  await setupQuery(page, sessionId, 'CREATE DATABASE IF NOT EXISTS `e2e_test`')
  await setupQuery(
    page,
    sessionId,
    `CREATE TABLE IF NOT EXISTS e2e_test.products (
       id INT AUTO_INCREMENT PRIMARY KEY,
       title VARCHAR(200) NOT NULL,
       price DECIMAL(10,2)
     ) ENGINE=InnoDB`
  )
  // Reset before seeding: without this each test appends three more rows to
  // whatever earlier runs left behind, and a spec that asserts on "the first
  // row" is then at the mercy of an unordered SELECT.
  await setupQuery(page, sessionId, 'TRUNCATE TABLE e2e_test.products')
  await setupQuery(
    page,
    sessionId,
    `INSERT INTO e2e_test.products (title, price)
       VALUES ('Widget', 9.99), ('Gadget', 19.99), ('Doohickey', 4.99)`
  )
}

/** Drop the e2e_test database. */
export async function teardownDatabase(page: Page, sessionId: string) {
  await page.request.post(`/api/v1/sessions/${sessionId}/query`, {
    data: { sql: 'DROP DATABASE IF EXISTS `e2e_test`' },
  })
}

/** Activate the seeded session, open `e2e_test.products` and switch to Data. */
export async function openProductsDataView(page: Page) {
  await page.goto('/')

  await page.locator('span.text-xs.truncate', { hasText: 'E2E Test Session' }).click()
  await page.getByRole('button', { name: 'e2e_test', exact: true }).click()
  await page.getByRole('button', { name: 'products', exact: true }).click()
  await page.getByRole('button', { name: 'Data', exact: true }).click()
  await expect(dataGridRows(page).first()).toBeVisible({ timeout: 10_000 })
}

/**
 * Click a session in the sidebar and open a new query tab via the context menu.
 * Needed because the editor (.cm-content) only exists inside an open query tab.
 */
export async function openSessionQueryTab(page: Page, sessionName: string) {
  const sessionButton = page.locator('button', {
    has: page.locator('span.text-xs.truncate', { hasText: sessionName })
  })
  await sessionButton.click() // activate the session
  const sessionRow = sessionButton.locator('xpath=ancestor::div[1]')
  await sessionRow.hover() // reveal the context menu button
  await sessionRow.getByRole('button', { name: `Actions for ${sessionName}` }).click()
  await sessionRow.getByRole('menuitem', { name: 'New Query', exact: true }).click()
}

/** Extended test with a fully set-up session + seeded DB. */
export const test = base.extend<{
  sessionId: string
}>({
  sessionId: async ({ page }, use) => {
    const id = await createTestSession(page)
    await seedDatabase(page, id)
    await use(id)
    await teardownDatabase(page, id)
    await deleteTestSession(page, id)
  },
})

export { expect }
