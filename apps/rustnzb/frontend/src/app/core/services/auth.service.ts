import { Injectable, computed, signal } from '@angular/core';
import { HttpClient, HttpErrorResponse } from '@angular/common/http';
import { Observable, catchError, filter, finalize, fromEvent, map, of, shareReplay, switchMap, take, tap, throwError, timeout } from 'rxjs';

export interface AuthStatus {
  auth_enabled: boolean;
  setup_required: boolean;
  /** False when this client may use the UI without logging in. */
  login_required?: boolean;
}

export interface SetupStatus {
  needs_setup: boolean;
  first_run: boolean;
  container: boolean;
}

export interface TokenResponse {
  access_token: string;
  refresh_token: string;
  token_type: string;
  expires_in: number;
}

const ACCESS_KEY = 'access_token';
const REFRESH_KEY = 'refresh_token';
const EXPIRES_KEY = 'access_token_expires_at';
// Refresh slightly early so a token never expires between check and use.
const EXPIRY_SKEW_MS = 30_000;
// How long to wait for another tab to store tokens rotated with our spent
// refresh token.
const CROSS_TAB_REFRESH_GRACE_MS = 5_000;

@Injectable({ providedIn: 'root' })
export class AuthService {
  private baseUrl = '/api/auth';

  private readonly accessToken = signal<string | null>(localStorage.getItem(ACCESS_KEY));
  // A stored token is only a claim: the server keeps tokens in memory, so a
  // restart (or expiry) invalidates it. Chrome and guarded routes wait until
  // the token has been confirmed against the server once per page load.
  private readonly verified = signal(false);
  /** The server lets this client in without a login. */
  readonly open = signal(false);
  readonly authenticated = computed(
    () => this.open() || (!!this.accessToken() && this.verified()),
  );

  private refresh$: Observable<TokenResponse> | null = null;
  private lastSpentRefresh: string | null = null;
  // Counts ended sessions. A refresh belongs to the session it started in, so
  // its result only counts while this is unchanged.
  private sessionEpoch = 0;
  private verify$: Observable<boolean> | null = null;

  constructor(private http: HttpClient) {}

  checkAuth(): Observable<AuthStatus> {
    return this.http.get<AuthStatus>(`${this.baseUrl}/status`);
  }

  setupStatus(): Observable<SetupStatus> {
    return this.http.get<SetupStatus>('/api/setup/status');
  }

  firstRun(body: {
    username: string;
    password: string;
    incomplete_dir: string;
    complete_dir: string;
    server_host: string;
  }): Observable<TokenResponse> {
    return this.http
      .post<TokenResponse>('/api/setup/first-run', body)
      .pipe(tap((res) => this.storeTokens(res)));
  }

  setup(username: string, password: string): Observable<TokenResponse> {
    return this.http
      .post<TokenResponse>(`${this.baseUrl}/setup`, { username, password })
      .pipe(tap((res) => this.storeTokens(res)));
  }

  login(username: string, password: string): Observable<TokenResponse> {
    return this.http
      .post<TokenResponse>(`${this.baseUrl}/login`, { username, password })
      .pipe(tap((res) => this.storeTokens(res)));
  }

  /**
   * Rotate tokens. Concurrent callers share one in-flight request: refresh
   * tokens are single-use, so parallel refreshes would revoke each other.
   * Fails without touching the stored tokens if the session ends meanwhile.
   */
  refresh(): Observable<TokenResponse> {
    if (!this.refresh$) {
      const refreshToken = localStorage.getItem(REFRESH_KEY);
      this.lastSpentRefresh = refreshToken;
      const epoch = this.sessionEpoch;
      const assertSameSession = () => {
        if (epoch !== this.sessionEpoch) throw new Error('Session ended during token refresh');
      };
      const request$: Observable<TokenResponse> = this.http
        .post<TokenResponse>(`${this.baseUrl}/refresh`, { refresh_token: refreshToken })
        .pipe(
          tap((res) => {
            assertSameSession();
            this.storeTokens(res);
          }),
          catchError((err) => {
            assertSameSession();
            return this.adoptTokensRotatedElsewhere(refreshToken ?? '', err);
          }),
          finalize(() => {
            if (this.refresh$ === request$) this.refresh$ = null;
          }),
          shareReplay({ bufferSize: 1, refCount: false }),
        );
      this.refresh$ = request$;
    }
    return this.refresh$;
  }

  /**
   * Another tab may have rotated the tokens after our refresh failed; only
   * discard a session nobody has replaced.
   *
   * The replacement is adopted but not trusted: another tab storing a token
   * is only a claim, so `verified` stays unset until a request carrying it
   * succeeds (`markSessionVerified`). Otherwise a retry that the server
   * rejects would still render the UI as authenticated until the next
   * refresh cycle.
   */
  discardFailedSession(): boolean {
    const stored = localStorage.getItem(REFRESH_KEY);
    const access = this.getAccessToken();
    if (stored && stored !== this.lastSpentRefresh && access) {
      // The replacement is the access token another tab stored, never the
      // refresh token sitting next to it.
      this.accessToken.set(access);
      return false;
    }
    this.clearTokens();
    return true;
  }

  /**
   * Confirm the current session: a request carrying its token succeeded.
   * Only a server-confirmed token counts, so an adopted or stored one never
   * shows authenticated content on its own.
   */
  markSessionVerified(): void {
    if (this.getAccessToken()) this.verified.set(true);
  }

  logout(): Observable<void> {
    const refreshToken = localStorage.getItem(REFRESH_KEY);
    this.clearTokens();
    return this.http.post<void>(`${this.baseUrl}/logout`, { refresh_token: refreshToken });
  }

  /**
   * Resolve whether the stored session is usable, confirming it with the
   * server on first use. The login may be optional for
   * this client, so the server is asked that first. Emits false (and clears tokens) when the server
   * rejects it; a network failure leaves the session in place.
   */
  ensureSession(): Observable<boolean> {
    if (this.authenticated()) return of(true);
    if (!this.verify$) {
      this.verify$ = this.checkAuth().pipe(
        map((status) => status.login_required === false),
        // Unreachable or refused: let the stored session decide.
        catchError(() => of(false)),
        tap((open) => this.open.set(open)),
        switchMap((open) => (open ? of(true) : this.verifyStoredSession())),
        finalize(() => (this.verify$ = null)),
        shareReplay({ bufferSize: 1, refCount: false }),
      );
    }
    return this.verify$;
  }

  private verifyStoredSession(): Observable<boolean> {
    if (!this.getAccessToken()) return of(false);
    const probe$: Observable<unknown> = this.accessTokenExpired()
      ? this.refresh()
      : this.http.get('/api/status');
    return probe$.pipe(
      map(() => true),
      catchError((err) => {
        const probed = this.getAccessToken();
        const rejected =
          err instanceof HttpErrorResponse && (err.status === 401 || err.status === 403);
        const replaced = this.getAccessToken() !== probed;
        if (rejected && !replaced) this.clearTokens();
        return of(!rejected || replaced);
      }),
      map((ok) => ok && this.isLoggedIn()),
      tap((ok) => this.verified.set(ok)),
    );
  }

  isLoggedIn(): boolean {
    return !!localStorage.getItem(ACCESS_KEY);
  }

  getAccessToken(): string | null {
    return localStorage.getItem(ACCESS_KEY);
  }

  private accessTokenExpired(): boolean {
    const expiresAt = Number(localStorage.getItem(EXPIRES_KEY));
    return !!expiresAt && Date.now() >= expiresAt - EXPIRY_SKEW_MS;
  }

  private adoptTokensRotatedElsewhere(spent: string, err: unknown): Observable<TokenResponse> {
    if (!(err instanceof HttpErrorResponse && (err.status === 401 || err.status === 403))) {
      return throwError(() => err);
    }
    const rotated = this.rotatedTokens(spent);
    if (rotated) return of(rotated);
    return fromEvent<StorageEvent>(window, 'storage').pipe(
      map(() => this.rotatedTokens(spent)),
      filter((t) => t !== null),
      take(1),
      timeout({
        first: CROSS_TAB_REFRESH_GRACE_MS,
        with: () => throwError(() => err),
      }),
    );
  }

  private rotatedTokens(spent: string): TokenResponse | null {
    const access = localStorage.getItem(ACCESS_KEY);
    const refresh = localStorage.getItem(REFRESH_KEY);
    if (!access || !refresh || refresh === spent) return null;
    this.accessToken.set(access);
    // Adopted, not confirmed: another tab storing a token is a claim, so the
    // session stays unverified until a request carrying it succeeds.
    const expires_in = (Number(localStorage.getItem(EXPIRES_KEY)) - Date.now()) / 1000;
    return { access_token: access, refresh_token: refresh, token_type: 'Bearer', expires_in };
  }

  private storeTokens(res: TokenResponse): void {
    localStorage.setItem(ACCESS_KEY, res.access_token);
    localStorage.setItem(REFRESH_KEY, res.refresh_token);
    if (res.expires_in) {
      localStorage.setItem(EXPIRES_KEY, String(Date.now() + res.expires_in * 1000));
    }
    this.accessToken.set(res.access_token);
    this.verified.set(true);
  }

  /** End the local session, including any refresh still in flight. */
  clearTokens(): void {
    this.sessionEpoch++;
    this.refresh$ = null;
    localStorage.removeItem(ACCESS_KEY);
    localStorage.removeItem(REFRESH_KEY);
    localStorage.removeItem(EXPIRES_KEY);
    this.accessToken.set(null);
    this.verified.set(false);
    // A 401 ends here too: re-check whether a login is needed.
    this.open.set(false);
  }
}
