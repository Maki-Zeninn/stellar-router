/**
 * Type definitions for stellar-router route configuration objects.
 *
 * These types describe the public shapes used by the router contracts and
 * the API server when configuring, registering, and inspecting routes.
 */

/** A Stellar contract/address identifier (StrKey, e.g. "C..." or "G..."). */
export type StellarAddress = string;

/** 1-64 character route name: ASCII letters, numbers, '-' or '/'. */
export type RouteName = string;

/** Ledger sequence number used for TTL/expiry values. */
export type LedgerSequence = number;

/**
 * Metadata attached to a route (router-core `RouteMetadata`).
 *
 * - `description`: max 256 characters
 * - `tags`: max 5 entries, each non-empty and <= 256 bytes
 * - `owner`: address of the route owner (use the contract/zero address as a
 *   sentinel when no owner is set)
 */
export interface RouteMetadata {
  description: string;
  tags: string[];
  owner: StellarAddress;
}

/**
 * On-chain route entry returned by router-core (`RouteEntry`).
 */
export interface RouteEntry {
  /** Resolved contract address for this route. */
  address: StellarAddress;
  /** Human-readable route name. */
  name: RouteName;
  /** Whether this specific route is paused. */
  paused: boolean;
  /** Address that last updated this route. */
  updated_by: StellarAddress;
  /**
   * Absolute ledger sequence after which the route is expired.
   * `null`/omitted means the route is permanent (no TTL).
   */
  expires_at?: LedgerSequence | null;
}

/**
 * Input for batch route registration (router-core `RouteRegisterInput`).
 */
export interface RouteRegisterInput {
  /** The route name to register. */
  name: RouteName;
  /** The contract address the route should resolve to. */
  address: StellarAddress;
}

/**
 * Options for registering a route via a client configuration.
 */
export interface RouteRegistrationConfig {
  /** Route name (must be unique and match the route name rules). */
  name: RouteName;
  /** Target contract address. */
  address: StellarAddress;
  /** Optional metadata to store with the route. */
  metadata?: RouteMetadata | null;
  /**
   * Optional time-to-live in ledgers. When provided, the route expires after
   * `ttl_ledgers` from the registration ledger. Omit for a permanent route.
   */
  ttl_ledgers?: LedgerSequence | null;
}

/**
 * Scoring inputs used by router-core to rank routes (`RouteScore`).
 * Each score field is in the range 0..=100.
 */
export interface RouteScore {
  liquidity_score: number;
  fee_bps: number;
  reliability_score: number;
}

/** A route/score pair for batch score updates. */
export interface RouteScoreInput {
  name: RouteName;
  score: RouteScore;
}

/**
 * Per-route middleware configuration (router-middleware `RouteConfig`).
 */
export interface RouteMiddlewareConfig {
  /** Max calls per window (0 = unlimited). */
  max_calls_per_window: number;
  /** Window size in seconds. */
  window_seconds: number;
  /** Whether this route is enabled. */
  enabled: boolean;
  /** Circuit breaker failure threshold (0 = disabled). */
  failure_threshold: number;
  /** Circuit breaker recovery window in seconds. */
  recovery_window_seconds: number;
  /** Max call log entries to keep (0 = disabled). */
  log_retention: number;
  /** Extra calls allowed above max_calls_per_window before rejection (0 = no burst). */
  burst_allowance: number;
}

/**
 * API server route details payload (POST /simulate `route_details`).
 */
export interface SimulateRouteDetails {
  name: RouteName;
  version?: number | null;
  expected_outputs?: string[] | null;
}

/**
 * API server route entry response (GET /routes/:name).
 */
export interface RouteEntryResponse {
  address: StellarAddress;
  name: RouteName;
  paused: boolean;
  updated_by: StellarAddress;
  metadata?: RouteMetadataResponse | null;
}

export interface RouteMetadataResponse {
  description: string;
  tags: string[];
  owner: StellarAddress;
}

/** API server route list response (GET /routes). */
export interface RouteListResponse {
  routes: RouteName[];
}
