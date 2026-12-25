import {
  HttpInterceptorFn,
  HttpErrorResponse,
  HttpRequest,
  HttpResponse,
} from '@angular/common/http';
import { inject } from '@angular/core';
import { MatDialog } from '@angular/material/dialog';
import { Router } from '@angular/router';
import { catchError, of, switchMap, tap, throwError } from 'rxjs';
import { StepUpDialogComponent } from '../../shared/step-up-dialog.component';
import { AuthService, TokenResponse } from '../services/auth.service';
import { markAuthHandled } from '../http/http-error';

function withToken<T>(req: HttpRequest<T>, token: string): HttpRequest<T> {
  return req.clone({ setHeaders: { Authorization: `Bearer ${token}` } });
}

/**
 * The WebDAV mount (`/dav`, not `/api/dav/...`). It accepts the session token
 * but sits outside the API's refresh flow, so a 401 there must never rotate
 * the single-use refresh token or bounce the user to the login page.
 */
function isWebDavRequest(url: string): boolean {
  let path: string;
  try {
    path = new URL(url, window.location.origin).pathname;
  } catch {
    return false;
  }
  return path === '/dav' || path.startsWith('/dav/');
}

export const authInterceptor: HttpInterceptorFn = (req, next) => {
  // Don't intercept auth endpoints
  if (req.url.includes('/api/auth/')) {
    return next(req);
  }

  const authService = inject(AuthService);
  const router = inject(Router);
  const dialog = inject(MatDialog);

  // With an optional login there may be no token, so this header is what
  // tells the server a write is not a foreign page's doing.
  if (req.method !== 'GET' && !isWebDavRequest(req.url)) {
    req = req.clone({ setHeaders: { 'X-Requested-With': 'rustnzb' } });
  }

  const token = authService.getAccessToken();
  if (token && !req.headers.has('Authorization')) {
    req = withToken(req, token);
  }

  return next(req).pipe(
    catchError((error: HttpErrorResponse) => {
      // 403, not 401: the session is still valid. Do not refresh it.
      // An API key cannot step up, so step_up_forbidden is left alone.
      const kind = (error.error as { error_kind?: string } | null)?.error_kind;
      if (
        error.status === 403 &&
        kind === 'step_up_required' &&
        !req.headers.has('X-Confirm-Password')
      ) {
        return dialog
          .open(StepUpDialogComponent, { width: '380px', autoFocus: 'dialog' })
          .afterClosed()
          .pipe(
            switchMap((password: string | null | undefined) => {
              if (!password) return throwError(() => error);
              return next(req.clone({ setHeaders: { 'X-Confirm-Password': password } }));
            }),
          );
      }

      if (error.status !== 401 || isWebDavRequest(req.url)) {
        return throwError(() => error);
      }

      // Tokens already rotated while this request was in flight: retry with
      // the current one rather than spending another single-use refresh token.
      const current = authService.getAccessToken();
      if (current && req.headers.get('Authorization') !== `Bearer ${current}`) {
        return next(withToken(req, current));
      }

      // Every concurrent 401 waits on the same refresh and then retries, so
      // parallel page loads all recover instead of only the first request.
      return authService.refresh().pipe(
        catchError((refreshError) => {
          // Another tab may have rotated the tokens after ours failed; only a
          // session nobody has replaced is discarded.
          if (!authService.discardFailedSession()) {
            const current = authService.getAccessToken();
            if (current) {
              return of({ access_token: current } as TokenResponse);
            }
          }
          authService.clearTokens();
          router.navigate(['/login']);
          markAuthHandled(refreshError);
          return throwError(() => refreshError);
        }),
        // The retried request is the server's confirmation of this token, so
        // a session adopted from another tab becomes authenticated here and
        // not before. A 401 from the retry falls through as an error.
        switchMap((tokens) =>
          next(withToken(req, tokens.access_token)).pipe(
            tap((event) => {
              if (event instanceof HttpResponse) authService.markSessionVerified();
            }),
          ),
        ),
      );
    }),
  );
};
