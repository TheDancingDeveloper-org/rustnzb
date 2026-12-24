/**
 * `test` for every spec: Playwright's, plus a check that the page threw
 * nothing. A component that fails to render leaves a blank page that loose
 * assertions can miss (GitHub #377).
 */
import { expect, test as base } from '@playwright/test';

export * from '@playwright/test';

export const test = base.extend<{ noUiErrors: void }>({
  noUiErrors: [
    async ({ page }, use) => {
      const errors: string[] = [];
      page.on('pageerror', (error) => errors.push(error.message));
      // Angular reports uncaught errors as console.error('ERROR', error).
      page.on('console', (message) => {
        if (message.type() === 'error' && message.text().startsWith('ERROR')) {
          errors.push(message.text());
        }
      });
      await use();
      expect(errors, 'uncaught errors in the web UI').toEqual([]);
    },
    { auto: true },
  ],
});
