import * as path from 'path';
import * as fs from 'fs';
import type { Page } from '@playwright/test';

const AUTH_STATE = path.resolve(__dirname, '../auth-state.json');

/** Read the access token from auth-state.json (written by global-setup). */
export function readToken(): string {
  const state = JSON.parse(fs.readFileSync(AUTH_STATE, 'utf8'));
  const token = state.origins?.[0]?.localStorage?.find(
    (e: { name: string }) => e.name === 'access_token',
  )?.value;
  if (!token) throw new Error('No access_token found in auth-state.json');
  return token;
}

/**
 * The access token of the page's own session. Use it for API calls made from a
 * spec, so that no request is built from a file's contents.
 */
export async function pageToken(page: Page): Promise<string> {
  if (page.url() === 'about:blank') await page.goto('/');
  const token = await page.evaluate(() => localStorage.getItem('access_token'));
  if (!token) throw new Error('No access_token in localStorage');
  return token;
}
