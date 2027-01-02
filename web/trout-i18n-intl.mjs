// Optional JavaScript ECMA-402 Intl host adapter for Trout i18n (#299 / #292).
//
// Design invariants:
// - Pure standard ES module with zero external dependencies: runs identically in
//   Node.js SSR and static browsers without requiring any native service.
// - Implements the versioned I01 LocaleProvider contract (`trout.i18n.contract.v1`,
//   v1.0) and evaluates I04 compiled/source message catalogs (`trout.i18n.catalog.v1`).
// - Strictly lazy: importing this module or checking unrelated pages initializes
//   zero Intl formatters and loads zero message catalogs.
// - Preserves exact decimal strings and 64-bit integers (> 2^53) across the Wasm
//   bridge via BigInt and decimal string formatting, rejecting lossy unsafe Numbers.
// - Enforces bounded LRU formatter caching keyed by complete effective options and
//   request-scoped immutable contexts with zero ambient global state mutation.
// - Detects missing locale data, unsupported options, and version/capability/host-data
//   mismatches without silent host-default fallbacks, preserving SSR strings on drift.

export const CONTRACT_SCHEMA_ID = "trout.i18n.contract.v1";
export const CONTRACT_MAJOR = 1;
export const CONTRACT_MINOR = 0;

export const HYDRATION_SCHEMA_ID = "trout.i18n.hydration.v1";
export const HYDRATION_SCRIPT_ID = "trout-i18n-hydration";

export const MAX_DECIMAL_DIGITS = 64;
export const MAX_TIME_ZONE_BYTES = 64;
export const MAX_OPTION_IDENT_BYTES = 16;

// Capability bitmask constants matching std/i18n/provider.tr.
export const CAP_NONE = 0;
export const CAP_MESSAGES = 1;
export const CAP_PLURALS = 2;
export const CAP_DECIMALS = 4;
export const CAP_CURRENCY = 8;
export const CAP_DATES = 16;
export const CAP_TIME_ZONES = 32;
export const CAP_COLLATION = 64;
export const CAP_CASE_MAPPING = 128;
export const CAP_NORMALIZATION = 256;
export const CAP_HOST_INTL_WEB =
  CAP_MESSAGES |
  CAP_PLURALS |
  CAP_DECIMALS |
  CAP_CURRENCY |
  CAP_DATES |
  CAP_TIME_ZONES |
  CAP_COLLATION;

// Hydration compatibility codes matching std/i18n/web.tr::compatibility_code.
export const COMPAT_MATCH = 0;
export const COMPAT_CONTRACT_MISMATCH = 1;
export const COMPAT_CAPABILITY_MISMATCH = 2;
export const COMPAT_OPTION_MISMATCH = 3;
export const COMPAT_DATA_MISMATCH = 4;

const DECIMAL_RE = /^([+-]?)([0-9]+)(?:\.([0-9]+))?(?:[eE]([+-]?[0-9]+))?$/;
const CURRENCY_RE = /^[A-Z]{3}$/;
const OPTION_IDENT_RE = /^[A-Za-z0-9](?:[A-Za-z0-9-]{0,14}[A-Za-z0-9])?$/;
const RTL_SCRIPTS = new Set(["Arab", "Hebr", "Syrc", "Thaa", "Nkoo", "Adlm", "Mend", "Rohg"]);
const RTL_LANGS = new Set(["ar", "he", "iw", "fa", "ur", "yi", "ji", "ps", "sd", "ug", "dv", "ku", "ckb"]);
const SCRIPT_BOUNDARIES = new Set(["zh-hant", "zh-hans", "sr-latn", "sr-cyrl", "uz-arab", "uz-cyrl", "az-cyrl", "az-arab", "bs-cyrl", "pa-arab", "ha-arab", "mn-mong"]);

export class I18nHostError extends Error {
  constructor(code, message, details = null) {
    super(message);
    this.name = "I18nHostError";
    this.code = code;
    this.details = details;
  }
}

export function currentContractVersion() {
  return Object.freeze({ major: CONTRACT_MAJOR, minor: CONTRACT_MINOR });
}

export function isContractCompatible(required, actual) {
  if (!required || !actual) return false;
  return (
    Number(required.major) === Number(actual.major) &&
    Number(actual.minor) >= Number(required.minor)
  );
}

/**
 * Deterministic writing direction matching std/i18n/lookup.tr::infer_direction.
 */
export function inferDirection(locale) {
  if (typeof locale !== "string" || locale.length === 0) {
    throw new I18nHostError("MalformedTag", "Locale tag must be a non-empty string");
  }
  const parts = locale.split("-");
  const lang = parts[0].toLowerCase();
  if (parts.length >= 2 && parts[1].length === 4) {
    const script = parts[1][0].toUpperCase() + parts[1].slice(1).toLowerCase();
    return RTL_SCRIPTS.has(script) ? "rtl" : "ltr";
  }
  return RTL_LANGS.has(lang) ? "rtl" : "ltr";
}

/**
 * Validates an explicit IANA time zone identifier (matching std/i18n/provider.tr).
 */
export function validateTimeZoneSyntax(tz) {
  if (typeof tz !== "string" || tz.length === 0 || tz.length > MAX_TIME_ZONE_BYTES) {
    throw new I18nHostError("InvalidTimeZone", "Explicit non-empty IANA time zone is required", { tz });
  }
  if (tz.startsWith("/") || tz.endsWith("/") || tz.includes("..") || tz.includes("//")) {
    throw new I18nHostError("InvalidTimeZone", `Malformed time zone identifier: ${tz}`, { tz });
  }
  for (let i = 0; i < tz.length; i++) {
    const c = tz.charCodeAt(i);
    const ok =
      (c >= 65 && c <= 90) ||
      (c >= 97 && c <= 122) ||
      (c >= 48 && c <= 57) ||
      c === 47 || // /
      c === 95 || // _
      c === 45 || // -
      c === 43; // +
    if (!ok) {
      throw new I18nHostError("InvalidTimeZone", `Invalid character in time zone: ${tz}`, { tz });
    }
  }
  return tz;
}

/**
 * Normalizes an exact decimal or 64-bit integer value into a canonical exact decimal string.
 * Rejects non-safe JS Number integers (> 2^53 - 1) to prevent silent IEEE-754 precision loss.
 */
export function normalizeExactDecimal(value) {
  if (typeof value === "bigint") {
    const s = value.toString(10);
    const digits = s.startsWith("-") ? s.length - 1 : s.length;
    if (digits > MAX_DECIMAL_DIGITS) {
      throw new I18nHostError("InvalidDecimal", `Decimal exceeds ${MAX_DECIMAL_DIGITS} digits`);
    }
    return s;
  }
  if (typeof value === "number") {
    if (!Number.isFinite(value)) {
      throw new I18nHostError("InvalidDecimal", "Non-finite number is not a valid exact decimal");
    }
    if (Math.abs(value) > Number.MAX_SAFE_INTEGER) {
      throw new I18nHostError(
        "InvalidDecimal",
        "Unsafe JS Number above 2^53 rejected; pass BigInt or exact decimal string"
      );
    }
    return String(value);
  }
  if (typeof value !== "string" || value.length === 0) {
    throw new I18nHostError("InvalidDecimal", "Decimal value must be a BigInt, safe Number, or exact decimal string");
  }
  const m = DECIMAL_RE.exec(value);
  if (!m) {
    throw new I18nHostError("InvalidDecimal", `Malformed decimal string: ${value}`);
  }
  const sign = m[1] === "-" ? "-" : "";
  const intDigits = m[2].replace(/^0+(?=[0-9])/, "");
  const fracDigits = m[3] || "";
  const expPart = m[4] ? `e${m[4]}` : "";
  if (intDigits.length + fracDigits.length > MAX_DECIMAL_DIGITS) {
    throw new I18nHostError("InvalidDecimal", `Decimal exceeds ${MAX_DECIMAL_DIGITS} significant digits`);
  }
  return `${sign}${intDigits}${fracDigits ? "." + fracDigits : ""}${expPart}`;
}

/**
 * Parses exact CLDR plural operands (n, i, v, w, f, t) without IEEE-754 rounding.
 * For integers above Number.MAX_SAFE_INTEGER, computes a mathematically CLDR-equivalent
 * safe Number preserving n >= 1_000_000 and exact modulo 10/100/1000/1_000_000 residues.
 */
export function parsePluralOperands(value) {
  const exact = normalizeExactDecimal(value);
  const m = DECIMAL_RE.exec(exact);
  if (!m || m[4]) {
    throw new I18nHostError("InvalidDecimal", `Exponent decimals not supported for plural operands: ${exact}`);
  }
  const negative = m[1] === "-";
  const intStr = m[2].replace(/^0+(?=[0-9])/, "");
  const fracStr = m[3] || "";
  const v = fracStr.length;
  const trimmedFrac = fracStr.replace(/0+$/, "");
  const w = trimmedFrac.length;
  const iBigInt = BigInt(intStr);
  const iMod100 = Number(iBigInt % 100n);
  const f = fracStr.length > 0 ? BigInt(fracStr) : 0n;
  const t = trimmedFrac.length > 0 ? BigInt(trimmedFrac) : 0n;

  let safeIntForIntl;
  if (iBigInt <= BigInt(Number.MAX_SAFE_INTEGER)) {
    safeIntForIntl = Number(iBigInt);
  } else {
    const modMillion = Number(iBigInt % 1000000n);
    safeIntForIntl = modMillion === 0 ? 1000000 : 1000000 + modMillion;
  }

  let safePluralNumber = safeIntForIntl;
  if (v > 0) {
    safePluralNumber = Number(`${safeIntForIntl}.${fracStr}`);
  }
  if (negative) {
    safePluralNumber = -safePluralNumber;
  }

  return Object.freeze({
    exact,
    negative,
    intStr,
    fracStr,
    iBigInt,
    iMod100,
    v,
    w,
    f,
    t,
    safePluralNumber,
  });
}

/**
 * Escapes plain text strictly at the HTML boundary (matching std/i18n/catalog.tr::escape_html_boundary).
 */
export function escapeHtmlBoundary(plainText) {
  return String(plainText)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

/**
 * Unescapes the 5 HTML entities produced by escapeHtmlBoundary.
 */
export function unescapeHtmlBoundary(htmlText) {
  return String(htmlText)
    .replace(/&#39;/g, "'")
    .replace(/&quot;/g, '"')
    .replace(/&gt;/g, ">")
    .replace(/&lt;/g, "<")
    .replace(/&amp;/g, "&");
}

/**
 * Serializes a JS value as JSON safe for embedding inside <script type="application/json">.
 */
export function serializeScriptSafeJson(value) {
  return JSON.stringify(value)
    .replace(/</g, "\\u003c")
    .replace(/>/g, "\\u003e")
    .replace(/&/g, "\\u0026")
    .replace(/\u2028/g, "\\u2028")
    .replace(/\u2029/g, "\\u2029");
}

/**
 * Deterministic 64-bit FNV-1a hex digest used for host Intl data fingerprinting.
 */
export function fnv1a64Hex(input) {
  const bytes = new TextEncoder().encode(String(input));
  let hash = 0xcbf29ce484222325n;
  const prime = 0x100000001b3n;
  const mask = 0xffffffffffffffffn;
  for (let i = 0; i < bytes.length; i++) {
    hash ^= BigInt(bytes[i]);
    hash = (hash * prime) & mask;
  }
  return hash.toString(16).padStart(16, "0");
}

function canonicalKey(obj) {
  const sorted = {};
  for (const k of Object.keys(obj).sort()) {
    if (obj[k] !== undefined) {
      sorted[k] = obj[k];
    }
  }
  return JSON.stringify(sorted);
}

/**
 * Bounded O(1) LRU cache for ECMA-402 Intl formatter instances keyed by complete effective options.
 */
export class BoundedFormatterCache {
  constructor({ maxEntries = 64 } = {}) {
    if (!Number.isInteger(maxEntries) || maxEntries < 1) {
      throw new I18nHostError("InvalidInput", "maxEntries must be a positive integer");
    }
    this._maxEntries = maxEntries;
    this._map = new Map();
    this._hits = 0;
    this._misses = 0;
    this._evictions = 0;
  }

  getOrCreate(keyObj, factory) {
    const key = typeof keyObj === "string" ? keyObj : canonicalKey(keyObj);
    if (this._map.has(key)) {
      const existing = this._map.get(key);
      // Promote to most-recently-used.
      this._map.delete(key);
      this._map.set(key, existing);
      this._hits += 1;
      return existing;
    }
    this._misses += 1;
    const created = factory();
    if (this._map.size >= this._maxEntries) {
      const oldestKey = this._map.keys().next().value;
      this._map.delete(oldestKey);
      this._evictions += 1;
    }
    this._map.set(key, created);
    return created;
  }

  clear() {
    this._map.clear();
  }

  stats() {
    return Object.freeze({
      size: this._map.size,
      maxEntries: this._maxEntries,
      hits: this._hits,
      misses: this._misses,
      evictions: this._evictions,
    });
  }
}

function primaryLanguage(tag) {
  return String(tag).split("-")[0].toLowerCase();
}

function defaultHostDataVersion() {
  if (typeof process !== "undefined" && process.versions && process.versions.icu) {
    return `ecma402-icu-${process.versions.icu}`;
  }
  return "ecma402-browser";
}

/**
 * Probes host ECMA-402 Intl capabilities for an explicit locale, timeZone, calendar,
 * and numberingSystem without permitting silent host-default fallbacks.
 */
export function probeHostCapabilities({
  locale,
  timeZone,
  calendar = "gregory",
  numberingSystem = undefined,
  currency = "USD",
  intl = globalThis.Intl,
  dataVersion = defaultHostDataVersion(),
} = {}) {
  if (!intl || typeof intl.NumberFormat !== "function" || typeof intl.DateTimeFormat !== "function") {
    throw new I18nHostError("UnsupportedFeature", "ECMA-402 Intl API is unavailable on this host");
  }
  if (typeof locale !== "string" || locale.length === 0) {
    throw new I18nHostError("MalformedTag", "Locale tag must be a non-empty string");
  }
  validateTimeZoneSyntax(timeZone);
  if (calendar !== undefined && !OPTION_IDENT_RE.test(calendar)) {
    throw new I18nHostError("UnsupportedFeature", `Invalid calendar identifier: ${calendar}`);
  }
  if (numberingSystem !== undefined && !OPTION_IDENT_RE.test(numberingSystem)) {
    throw new I18nHostError("UnsupportedFeature", `Invalid numberingSystem identifier: ${numberingSystem}`);
  }

  let canonicalLocale;
  try {
    const canon = intl.getCanonicalLocales(locale);
    if (!canon || canon.length === 0) {
      throw new I18nHostError("MalformedTag", `Malformed BCP 47 locale: ${locale}`);
    }
    canonicalLocale = canon[0];
  } catch (err) {
    if (err instanceof I18nHostError) throw err;
    throw new I18nHostError("MalformedTag", `Malformed BCP 47 locale: ${locale}`, { cause: err.message });
  }

  // Detect missing host locale data rather than allowing silent fallback to host default.
  const supportedNum =
    typeof intl.NumberFormat.supportedLocalesOf === "function"
      ? intl.NumberFormat.supportedLocalesOf([canonicalLocale])
      : [];
  const supportedDate =
    typeof intl.DateTimeFormat.supportedLocalesOf === "function"
      ? intl.DateTimeFormat.supportedLocalesOf([canonicalLocale])
      : [];
  if (supportedNum.length === 0 || supportedDate.length === 0) {
    throw new I18nHostError("MissingData", `Host Intl is missing locale data for '${canonicalLocale}'`, {
      locale: canonicalLocale,
    });
  }

  // Probe NumberFormat (with explicit numberingSystem if requested).
  const numOpts = numberingSystem ? { numberingSystem } : {};
  let numFmt;
  try {
    numFmt = new intl.NumberFormat(canonicalLocale, numOpts);
  } catch (err) {
    throw new I18nHostError("UnsupportedFeature", `NumberFormat rejected options for '${canonicalLocale}'`, {
      cause: err.message,
    });
  }
  const numResolved = numFmt.resolvedOptions();
  if (primaryLanguage(numResolved.locale) !== primaryLanguage(canonicalLocale)) {
    throw new I18nHostError(
      "MissingData",
      `Host Intl fell back from '${canonicalLocale}' to '${numResolved.locale}'`,
      { requested: canonicalLocale, resolved: numResolved.locale }
    );
  }
  if (numberingSystem && numResolved.numberingSystem.toLowerCase() !== numberingSystem.toLowerCase()) {
    throw new I18nHostError(
      "UnsupportedFeature",
      `Host Intl does not support numberingSystem '${numberingSystem}' (resolved '${numResolved.numberingSystem}')`,
      { requested: numberingSystem, resolved: numResolved.numberingSystem }
    );
  }

  // Probe timeZone separately first so unknown time zones always report InvalidTimeZone
  // and unsupported calendars always report UnsupportedFeature deterministically.
  let tzFmt;
  try {
    tzFmt = new intl.DateTimeFormat(canonicalLocale, { timeZone });
  } catch (err) {
    throw new I18nHostError("InvalidTimeZone", `Host Intl rejected timeZone '${timeZone}'`, {
      timeZone,
      cause: err.message,
    });
  }
  const tzResolved = tzFmt.resolvedOptions();
  if (primaryLanguage(tzResolved.locale) !== primaryLanguage(canonicalLocale)) {
    throw new I18nHostError(
      "MissingData",
      `Host DateTimeFormat fell back from '${canonicalLocale}' to '${tzResolved.locale}'`,
      { requested: canonicalLocale, resolved: tzResolved.locale }
    );
  }
  if (tzResolved.timeZone !== timeZone) {
    throw new I18nHostError(
      "InvalidTimeZone",
      `Host Intl resolved timeZone '${tzResolved.timeZone}' instead of requested '${timeZone}'`,
      { requested: timeZone, resolved: tzResolved.timeZone }
    );
  }

  // Probe DateTimeFormat with explicit timeZone, calendar, and numberingSystem.
  const effectiveNumberingSystem = numResolved.numberingSystem;
  const dateOpts = {
    timeZone,
    calendar,
    numberingSystem: effectiveNumberingSystem,
    dateStyle: "medium",
    timeStyle: "long",
  };
  let dateFmt;
  try {
    dateFmt = new intl.DateTimeFormat(canonicalLocale, dateOpts);
  } catch (err) {
    throw new I18nHostError(
      "UnsupportedFeature",
      `Host Intl rejected calendar '${calendar}' or numberingSystem '${effectiveNumberingSystem}'`,
      { timeZone, calendar, numberingSystem: effectiveNumberingSystem, cause: err.message }
    );
  }
  const dateResolved = dateFmt.resolvedOptions();
  if (calendar && dateResolved.calendar.toLowerCase() !== calendar.toLowerCase()) {
    throw new I18nHostError(
      "UnsupportedFeature",
      `Host Intl does not support calendar '${calendar}' (resolved '${dateResolved.calendar}')`,
      { requested: calendar, resolved: dateResolved.calendar }
    );
  }

  // Probe PluralRules, Currency, and Collator capabilities.
  let flags = CAP_MESSAGES | CAP_DECIMALS | CAP_DATES | CAP_TIME_ZONES;
  let pluralProbe = "";
  if (typeof intl.PluralRules === "function") {
    const pr = new intl.PluralRules(canonicalLocale, { type: "cardinal" });
    pluralProbe = [0, 1, 2, 3, 5, 11, 21].map((n) => pr.select(n)).join(",");
    flags |= CAP_PLURALS;
  }

  let currencyProbe = "";
  try {
    const curFmt = new intl.NumberFormat(canonicalLocale, {
      style: "currency",
      currency,
      numberingSystem: effectiveNumberingSystem,
    });
    currencyProbe = curFmt.format("1234.50");
    flags |= CAP_CURRENCY;
  } catch {
    // Currency capability absent if host rejects.
  }

  if (typeof intl.Collator === "function") {
    flags |= CAP_COLLATION;
  }

  // Compute deterministic host-data fingerprint covering number, currency, plural, and DST dates.
  const dstProbe1 = dateFmt.format(new Date("2026-03-08T06:30:00Z"));
  const dstProbe2 = dateFmt.format(new Date("2026-03-08T07:30:00Z"));
  const bigProbe = numFmt.format("9007199254740993");
  const fingerprintMaterial = JSON.stringify({
    contract: `${CONTRACT_MAJOR}.${CONTRACT_MINOR}`,
    locale: canonicalLocale,
    calendar: dateResolved.calendar,
    numberingSystem: effectiveNumberingSystem,
    timeZone: dateResolved.timeZone,
    flags,
    dataVersion,
    currency,
    currencyProbe,
    bigProbe,
    pluralProbe,
    dstProbe1,
    dstProbe2,
  });
  const hostDataFingerprint = `intl-v1-${fnv1a64Hex(fingerprintMaterial)}`;

  const capabilities = Object.freeze({
    contract: currentContractVersion(),
    kind: "host_intl",
    flags,
    data_version: dataVersion,
  });

  return Object.freeze({
    locale: canonicalLocale,
    dir: inferDirection(canonicalLocale),
    calendar: dateResolved.calendar,
    numberingSystem: effectiveNumberingSystem,
    timeZone: dateResolved.timeZone,
    currency,
    capabilities,
    hostDataFingerprint,
  });
}

/**
 * Optional ECMA-402 Intl host adapter implementing the Trout I01 LocaleProvider contract
 * with bounded LRU formatter caching and strict per-request option isolation.
 */
export function createHostIntlAdapter({
  maxCacheEntries = 64,
  intl = globalThis.Intl,
  dataVersion = defaultHostDataVersion(),
} = {}) {
  const cache = new BoundedFormatterCache({ maxEntries: maxCacheEntries });

  function createRequestContext({
    locale,
    timeZone,
    calendar = "gregory",
    numberingSystem = undefined,
    currency = "USD",
  }) {
    return probeHostCapabilities({
      locale,
      timeZone,
      calendar,
      numberingSystem,
      currency,
      intl,
      dataVersion,
    });
  }

  function selectPlural(ctx, ruleType, value) {
    if (!ctx || !(ctx.capabilities.flags & CAP_PLURALS)) {
      throw new I18nHostError("UnsupportedFeature", "PluralRules capability is unavailable");
    }
    const type = ruleType === "ordinal" ? "ordinal" : "cardinal";
    const ops = parsePluralOperands(value);
    const key = {
      kind: "PluralRules",
      locale: ctx.locale,
      type,
      minimumFractionDigits: ops.v,
      maximumFractionDigits: ops.v,
    };
    const pr = cache.getOrCreate(
      key,
      () =>
        new intl.PluralRules(ctx.locale, {
          type,
          minimumFractionDigits: ops.v,
          maximumFractionDigits: ops.v,
        })
    );
    return pr.select(ops.safePluralNumber);
  }

  function formatDecimal(ctx, value, options = {}) {
    if (!ctx || !(ctx.capabilities.flags & CAP_DECIMALS)) {
      throw new I18nHostError("UnsupportedFeature", "NumberFormat decimal capability is unavailable");
    }
    const exact = normalizeExactDecimal(value);
    const effective = {
      kind: "NumberFormat:decimal",
      locale: ctx.locale,
      numberingSystem: ctx.numberingSystem,
      useGrouping: options.useGrouping !== undefined ? options.useGrouping : "auto",
      minimumFractionDigits: options.minimumFractionDigits,
      maximumFractionDigits: options.maximumFractionDigits,
      signDisplay: options.signDisplay || "auto",
    };
    const nf = cache.getOrCreate(effective, () => {
      const opts = {
        numberingSystem: effective.numberingSystem,
        useGrouping: effective.useGrouping,
        signDisplay: effective.signDisplay,
      };
      if (effective.minimumFractionDigits !== undefined) {
        opts.minimumFractionDigits = effective.minimumFractionDigits;
      }
      if (effective.maximumFractionDigits !== undefined) {
        opts.maximumFractionDigits = effective.maximumFractionDigits;
      }
      return new intl.NumberFormat(ctx.locale, opts);
    });
    return nf.format(exact);
  }

  function formatCurrency(ctx, value, currencyCode, options = {}) {
    if (!ctx || !(ctx.capabilities.flags & CAP_CURRENCY)) {
      throw new I18nHostError("UnsupportedFeature", "Currency formatting capability is unavailable");
    }
    const currency = currencyCode || ctx.currency;
    if (typeof currency !== "string" || !CURRENCY_RE.test(currency)) {
      throw new I18nHostError("InvalidCurrencyCode", `Invalid ISO 4217 currency code: ${currency}`);
    }
    const exact = normalizeExactDecimal(value);
    const effective = {
      kind: "NumberFormat:currency",
      locale: ctx.locale,
      numberingSystem: ctx.numberingSystem,
      style: "currency",
      currency,
      currencyDisplay: options.currencyDisplay || "symbol",
      useGrouping: options.useGrouping !== undefined ? options.useGrouping : "auto",
    };
    const cf = cache.getOrCreate(
      effective,
      () =>
        new intl.NumberFormat(ctx.locale, {
          style: "currency",
          currency: effective.currency,
          currencyDisplay: effective.currencyDisplay,
          numberingSystem: effective.numberingSystem,
          useGrouping: effective.useGrouping,
        })
    );
    return cf.format(exact);
  }

  function formatDate(ctx, instant, options = {}) {
    if (!ctx || !(ctx.capabilities.flags & CAP_DATES) || !(ctx.capabilities.flags & CAP_TIME_ZONES)) {
      throw new I18nHostError("UnsupportedFeature", "Zoned DateTimeFormat capability is unavailable");
    }
    const timeZone = options.timeZone || ctx.timeZone;
    validateTimeZoneSyntax(timeZone);
    const dateObj = instant instanceof Date ? instant : new Date(instant);
    if (Number.isNaN(dateObj.getTime())) {
      throw new I18nHostError("InvalidDate", `Invalid UTC instant: ${instant}`);
    }
    const effective = {
      kind: "DateTimeFormat",
      locale: ctx.locale,
      calendar: options.calendar || ctx.calendar,
      numberingSystem: options.numberingSystem || ctx.numberingSystem,
      timeZone,
      dateStyle: options.dateStyle || "medium",
      timeStyle: options.timeStyle || "long",
      hourCycle: options.hourCycle,
    };
    const dtf = cache.getOrCreate(effective, () => {
      const opts = {
        calendar: effective.calendar,
        numberingSystem: effective.numberingSystem,
        timeZone: effective.timeZone,
        dateStyle: effective.dateStyle,
        timeStyle: effective.timeStyle,
      };
      if (effective.hourCycle) {
        opts.hourCycle = effective.hourCycle;
      }
      return new intl.DateTimeFormat(ctx.locale, opts);
    });
    return dtf.format(dateObj);
  }

  function compareStrings(ctx, a, b, options = {}) {
    if (!ctx || !(ctx.capabilities.flags & CAP_COLLATION)) {
      throw new I18nHostError("UnsupportedFeature", "Collator capability is unavailable");
    }
    const effective = {
      kind: "Collator",
      locale: ctx.locale,
      usage: options.usage || "sort",
      sensitivity: options.sensitivity || "variant",
      numeric: Boolean(options.numeric),
      ignorePunctuation: Boolean(options.ignorePunctuation),
    };
    const col = cache.getOrCreate(
      effective,
      () =>
        new intl.Collator(ctx.locale, {
          usage: effective.usage,
          sensitivity: effective.sensitivity,
          numeric: effective.numeric,
          ignorePunctuation: effective.ignorePunctuation,
        })
    );
    return col.compare(String(a), String(b));
  }

  return Object.freeze({
    schema: CONTRACT_SCHEMA_ID,
    contract: currentContractVersion(),
    createRequestContext,
    selectPlural,
    formatDecimal,
    formatCurrency,
    formatDate,
    compareStrings,
    cacheStats: () => cache.stats(),
    clearCache: () => cache.clear(),
  });
}

/**
 * Wraps a freestanding Trout Wasm instance (e.g. examples/wasm/i18n/page_i18n.wasm)
 * so exact i64 values (> 2^53) and contract checks run directly through Wasm.
 */
export function createWasmI18nBridge(wasmInstance) {
  if (!wasmInstance || !wasmInstance.exports) {
    throw new I18nHostError("InvalidInput", "Expected instantiated WebAssembly.Instance");
  }
  const exports = wasmInstance.exports;
  return Object.freeze({
    exports,
    exactI64Add(a, b) {
      const ba = typeof a === "bigint" ? a : BigInt(normalizeExactDecimal(a));
      const bb = typeof b === "bigint" ? b : BigInt(normalizeExactDecimal(b));
      if (typeof exports.exact_i64_add !== "function") {
        throw new I18nHostError("UnsupportedFeature", "Wasm module does not export exact_i64_add");
      }
      return exports.exact_i64_add(ba, bb);
    },
    exactI64Roundtrip(v) {
      const bv = typeof v === "bigint" ? v : BigInt(normalizeExactDecimal(v));
      if (typeof exports.exact_i64_roundtrip !== "function") {
        throw new I18nHostError("UnsupportedFeature", "Wasm module does not export exact_i64_roundtrip");
      }
      return exports.exact_i64_roundtrip(bv);
    },
    directionCodeForLocaleIndex(localeIndex) {
      if (typeof exports.direction_code_by_index !== "function") {
        return null;
      }
      return Number(exports.direction_code_by_index(BigInt(localeIndex)));
    },
    compatibilityCode(contractOk, capsOk, optionsOk, dataOk) {
      if (typeof exports.check_compat_flags !== "function") {
        return null;
      }
      return Number(
        exports.check_compat_flags(
          contractOk ? 1n : 0n,
          capsOk ? 1n : 0n,
          optionsOk ? 1n : 0n,
          dataOk ? 1n : 0n
        )
      );
    },
  });
}

function catalogParent(tag) {
  const lower = String(tag).toLowerCase();
  if (SCRIPT_BOUNDARIES.has(lower)) return null;
  const idx = tag.lastIndexOf("-");
  if (idx <= 0) return null;
  return tag.slice(0, idx);
}

/**
 * Parses a flat I04 message template into literal and placeholder segments without
 * runtime expression evaluation. Escaped `{{` and `}}` become literal braces.
 */
function parseTemplateSegments(pattern) {
  const segs = [];
  let lit = "";
  let i = 0;
  while (i < pattern.length) {
    const ch = pattern[i];
    if (ch === "{") {
      if (pattern[i + 1] === "{") {
        lit += "{";
        i += 2;
      } else {
        if (lit.length > 0) {
          segs.push({ kind: "lit", text: lit });
          lit = "";
        }
        const close = pattern.indexOf("}", i + 1);
        if (close < 0) {
          throw new I18nHostError("InvalidInput", `Unclosed placeholder in pattern: ${pattern}`);
        }
        const name = pattern.slice(i + 1, close).trim();
        segs.push({ kind: "var", name });
        i = close + 1;
      }
    } else if (ch === "}" && pattern[i + 1] === "}") {
      lit += "}";
      i += 2;
    } else {
      lit += ch;
      i += 1;
    }
  }
  if (lit.length > 0) {
    segs.push({ kind: "lit", text: lit });
  }
  return segs;
}

/**
 * Runtime over the exact same `trout.i18n.catalog.v1` JSON catalog compiled by
 * `trout i18n compile`. Immutable once loaded; zero global mutable state.
 */
export function createCatalogRuntime(manifest, localeBundles) {
  if (!manifest || manifest.schema !== "trout.i18n.catalog.v1") {
    throw new I18nHostError("InvalidInput", "Expected trout.i18n.catalog.v1 catalog manifest");
  }
  const sourceLocale = manifest.source_locale;
  const fallbacks = manifest.fallbacks || {};
  const sourceBundle = localeBundles[sourceLocale];
  if (!sourceBundle || !sourceBundle.messages) {
    throw new I18nHostError("MissingData", `Missing source locale bundle '${sourceLocale}'`);
  }
  const placeholderSchemas = {};
  for (const [msgId, def] of Object.entries(sourceBundle.messages)) {
    placeholderSchemas[msgId] = def.placeholders || {};
  }

  function findMessage(locale, messageId) {
    const visited = new Set();
    let cur = locale;
    let hops = 0;
    while (cur && !visited.has(cur)) {
      visited.add(cur);
      const bundle = localeBundles[cur];
      if (bundle && bundle.messages && Object.prototype.hasOwnProperty.call(bundle.messages, messageId)) {
        return {
          resolvedLocale: cur,
          fallbackHops: hops,
          def: bundle.messages[messageId],
        };
      }
      const next = fallbacks[cur] || catalogParent(cur);
      cur = next;
      hops += 1;
    }
    if (!visited.has(sourceLocale) && sourceBundle.messages[messageId]) {
      return {
        resolvedLocale: sourceLocale,
        fallbackHops: hops,
        def: sourceBundle.messages[messageId],
      };
    }
    throw new I18nHostError("MissingData", `Message '${messageId}' not found for locale '${locale}'`);
  }

  function formatPlaceholder(adapter, ctx, pType, rawVal) {
    if (pType === "text") {
      if (typeof rawVal !== "string") {
        throw new I18nHostError("InvalidInput", "Expected string for text placeholder");
      }
      return rawVal;
    }
    if (pType === "int") {
      return adapter.formatDecimal(ctx, rawVal, { useGrouping: false, maximumFractionDigits: 0 });
    }
    if (pType === "decimal") {
      return adapter.formatDecimal(ctx, rawVal);
    }
    if (pType === "plural") {
      return adapter.formatDecimal(ctx, rawVal);
    }
    if (pType === "currency") {
      if (!rawVal || typeof rawVal !== "object") {
        throw new I18nHostError("InvalidInput", "Expected { amount, currency } for currency placeholder");
      }
      return adapter.formatCurrency(ctx, rawVal.amount, rawVal.currency, rawVal.options || {});
    }
    if (pType === "date" || pType === "zoned_date") {
      if (typeof rawVal === "string" || rawVal instanceof Date) {
        return adapter.formatDate(ctx, rawVal);
      }
      if (rawVal && typeof rawVal === "object") {
        return adapter.formatDate(ctx, rawVal.instant, rawVal.options || {});
      }
      throw new I18nHostError("InvalidInput", "Expected instant or { instant, options } for date placeholder");
    }
    throw new I18nHostError("InvalidInput", `Unknown placeholder type '${pType}'`);
  }

  function renderMessage(adapter, ctx, messageId, args = {}) {
    const hit = findMessage(ctx.locale, messageId);
    const schema = placeholderSchemas[messageId] || {};
    let pattern;
    let pluralCategory = "other";

    if (hit.def.plural) {
      const selName = hit.def.plural.selector;
      if (!Object.prototype.hasOwnProperty.call(args, selName)) {
        throw new I18nHostError("InvalidInput", `Missing plural selector argument '${selName}'`);
      }
      pluralCategory = adapter.selectPlural(ctx, "cardinal", args[selName]);
      pattern =
        hit.def.plural.cases[pluralCategory] !== undefined
          ? hit.def.plural.cases[pluralCategory]
          : hit.def.plural.cases.other;
    } else {
      pattern = hit.def.text;
    }

    const segments = parseTemplateSegments(pattern);
    let out = "";
    for (const seg of segments) {
      if (seg.kind === "lit") {
        out += seg.text;
      } else {
        if (!Object.prototype.hasOwnProperty.call(args, seg.name)) {
          throw new I18nHostError("InvalidInput", `Missing placeholder '${seg.name}' for '${messageId}'`);
        }
        const pType = schema[seg.name] || "text";
        out += formatPlaceholder(adapter, ctx, pType, args[seg.name]);
      }
    }

    return Object.freeze({
      text: out,
      resolvedLocale: hit.resolvedLocale,
      pluralCategory,
      fallbackHops: hit.fallbackHops,
    });
  }

  return Object.freeze({
    catalogId: manifest.catalog_id,
    sourceLocale,
    locales: Object.freeze([...manifest.locales]),
    renderMessage,
  });
}

/**
 * Pure deterministic compatibility check matching std/i18n/web.tr::check_hydration_compatibility.
 */
export function checkHydrationCompatibility(serverState, clientCtx, wasmBridge = null) {
  const mismatches = [];
  const contractOk = isContractCompatible(serverState.contract, clientCtx.capabilities.contract);
  if (!contractOk) {
    mismatches.push({
      kind: "contract",
      server: serverState.contract,
      client: clientCtx.capabilities.contract,
    });
  }
  const serverFlags = Number(serverState.capabilities.flags);
  const clientFlags = Number(clientCtx.capabilities.flags);
  const capsOk = (clientFlags & serverFlags) === serverFlags;
  if (!capsOk) {
    mismatches.push({
      kind: "capabilities",
      serverFlags,
      clientFlags,
      missingFlags: serverFlags & ~clientFlags,
    });
  }
  const optionsOk =
    serverState.locale.toLowerCase() === clientCtx.locale.toLowerCase() &&
    serverState.calendar.toLowerCase() === clientCtx.calendar.toLowerCase() &&
    serverState.numbering_system.toLowerCase() === clientCtx.numberingSystem.toLowerCase() &&
    serverState.time_zone === clientCtx.timeZone;
  if (!optionsOk) {
    mismatches.push({
      kind: "options",
      server: {
        locale: serverState.locale,
        calendar: serverState.calendar,
        numbering_system: serverState.numbering_system,
        time_zone: serverState.time_zone,
      },
      client: {
        locale: clientCtx.locale,
        calendar: clientCtx.calendar,
        numbering_system: clientCtx.numberingSystem,
        time_zone: clientCtx.timeZone,
      },
    });
  }
  const dataOk = serverState.host_data_fingerprint === clientCtx.hostDataFingerprint;
  if (!dataOk) {
    mismatches.push({
      kind: "host_data",
      serverFingerprint: serverState.host_data_fingerprint,
      clientFingerprint: clientCtx.hostDataFingerprint,
      serverDataVersion: serverState.capabilities.data_version,
      clientDataVersion: clientCtx.capabilities.data_version,
    });
  }

  let code = COMPAT_MATCH;
  let reason = "match";
  if (!contractOk) {
    code = COMPAT_CONTRACT_MISMATCH;
    reason = "contract_mismatch";
  } else if (!capsOk) {
    code = COMPAT_CAPABILITY_MISMATCH;
    reason = "capability_mismatch";
  } else if (!optionsOk) {
    code = COMPAT_OPTION_MISMATCH;
    reason = "option_mismatch";
  } else if (!dataOk) {
    code = COMPAT_DATA_MISMATCH;
    reason = "host_data_mismatch";
  }

  if (wasmBridge) {
    const wasmCode = wasmBridge.compatibilityCode(contractOk, capsOk, optionsOk, dataOk);
    if (wasmCode !== null && wasmCode !== code) {
      throw new I18nHostError("InvalidInput", `Wasm compatibility code (${wasmCode}) disagreed with JS (${code})`);
    }
  }

  return Object.freeze({ compatible: code === COMPAT_MATCH, code, reason, mismatches });
}

/**
 * Renders the minimal internationalized page (title with translated placeholder,
 * one plural + currency summary, one standalone currency, one zoned date with
 * translated time-zone placeholder, and one exact large-integer reference).
 */
export function renderPageSlots({ adapter, catalog, requestContext, pageModel, wasmBridge = null }) {
  // Preserve exact i64 across Wasm bridge when a Wasm module is attached.
  let orderIdExact = normalizeExactDecimal(pageModel.orderId);
  if (wasmBridge) {
    const echoed = wasmBridge.exactI64Roundtrip(BigInt(orderIdExact));
    orderIdExact = echoed.toString(10);
  }

  const regionLabel = catalog.renderMessage(adapter, requestContext, "label.region").text;
  const zoneLabel = catalog.renderMessage(adapter, requestContext, "label.zone_dst").text;

  const titleRes = catalog.renderMessage(adapter, requestContext, "page.title", {
    customer: pageModel.customerName,
    region_label: regionLabel,
  });
  const currencyFormatted = adapter.formatCurrency(
    requestContext,
    pageModel.amountDecimal,
    pageModel.currency || requestContext.currency
  );
  const pluralRes = catalog.renderMessage(adapter, requestContext, "order.summary", {
    count: normalizeExactDecimal(pageModel.count),
    total: {
      amount: normalizeExactDecimal(pageModel.amountDecimal),
      currency: pageModel.currency || requestContext.currency,
    },
  });
  const dateRes = catalog.renderMessage(adapter, requestContext, "order.delivery", {
    ship_at: { instant: pageModel.utcInstant },
    zone_label: zoneLabel,
  });
  const refRes = catalog.renderMessage(adapter, requestContext, "order.reference", {
    order_id: orderIdExact,
  });

  return Object.freeze({
    slots: Object.freeze({
      title: titleRes.text,
      plural: pluralRes.text,
      currency: currencyFormatted,
      date: dateRes.text,
      reference: refRes.text,
    }),
    pluralCategory: pluralRes.pluralCategory,
    orderIdExact,
  });
}

/**
 * Server-renders a complete HTML document carrying <html lang dir>, HTML-escaped
 * data-i18n-slot elements, and the script-safe #trout-i18n-hydration JSON payload.
 */
export function renderServerPage({
  adapter,
  catalog,
  requestContext,
  pageModel,
  wasmBridge = null,
  preserveSsrOnMismatch = true,
}) {
  const { slots, pluralCategory, orderIdExact } = renderPageSlots({
    adapter,
    catalog,
    requestContext,
    pageModel,
    wasmBridge,
  });

  const hydrationState = Object.freeze({
    schema: HYDRATION_SCHEMA_ID,
    contract: requestContext.capabilities.contract,
    catalog_id: catalog.catalogId,
    locale: requestContext.locale,
    dir: requestContext.dir,
    calendar: requestContext.calendar,
    numbering_system: requestContext.numberingSystem,
    time_zone: requestContext.timeZone,
    capabilities: requestContext.capabilities,
    host_data_fingerprint: requestContext.hostDataFingerprint,
    preserve_ssr_on_mismatch: Boolean(preserveSsrOnMismatch),
    page_model: Object.freeze({
      customerName: pageModel.customerName,
      count: normalizeExactDecimal(pageModel.count),
      amountDecimal: normalizeExactDecimal(pageModel.amountDecimal),
      currency: pageModel.currency || requestContext.currency,
      utcInstant: pageModel.utcInstant,
      orderId: orderIdExact,
    }),
    ssr_slots: slots,
  });

  const escTitle = escapeHtmlBoundary(slots.title);
  const escPlural = escapeHtmlBoundary(slots.plural);
  const escCurrency = escapeHtmlBoundary(slots.currency);
  const escDate = escapeHtmlBoundary(slots.date);
  const escRef = escapeHtmlBoundary(slots.reference);
  const jsonText = serializeScriptSafeJson(hydrationState);

  const html =
    `<!doctype html>\n` +
    `<html lang="${escapeHtmlBoundary(requestContext.locale)}" dir="${escapeHtmlBoundary(requestContext.dir)}">\n` +
    `<head>\n` +
    `<meta charset="utf-8">\n` +
    `<title>${escTitle}</title>\n` +
    `</head>\n` +
    `<body>\n` +
    `<main data-i18n-root="true">\n` +
    `<h1 data-i18n-slot="title">${escTitle}</h1>\n` +
    `<p data-i18n-slot="plural">${escPlural}</p>\n` +
    `<p data-i18n-slot="currency">${escCurrency}</p>\n` +
    `<time data-i18n-slot="date">${escDate}</time>\n` +
    `<p data-i18n-slot="reference">${escRef}</p>\n` +
    `</main>\n` +
    `<script id="${HYDRATION_SCRIPT_ID}" type="application/json">${jsonText}</script>\n` +
    `</body>\n` +
    `</html>\n`;

  return Object.freeze({
    html,
    state: hydrationState,
    slots,
    pluralCategory,
    httpHeaders: Object.freeze({
      "content-language": requestContext.locale,
      vary: "Accept-Language",
      "content-type": "text/html; charset=utf-8",
    }),
  });
}

/**
 * Lightweight HTML document wrapper for headless Node.js hydration verification
 * when a browser DOM is not present; mirrors the browser Document interface used by hydratePage.
 */
export function parseSsrHtmlDocument(html) {
  const htmlTagMatch = /<html\s+lang="([^"]*)"\s+dir="([^"]*)"\s*>/i.exec(html);
  const lang = htmlTagMatch ? unescapeHtmlBoundary(htmlTagMatch[1]) : "";
  const dir = htmlTagMatch ? unescapeHtmlBoundary(htmlTagMatch[2]) : "";

  const slotMap = new Map();
  const slotRe = /<([a-z0-9]+)\s+data-i18n-slot="([^"]+)"[^>]*>([\s\S]*?)<\/\1>/gi;
  let m;
  while ((m = slotRe.exec(html)) !== null) {
    const slotName = m[2];
    slotMap.set(slotName, {
      slot: slotName,
      textContent: unescapeHtmlBoundary(m[3]),
      mutations: 0,
    });
  }

  const scriptRe = new RegExp(
    `<script\\s+id="${HYDRATION_SCRIPT_ID}"\\s+type="application/json">([\\s\\S]*?)<\\/script>`,
    "i"
  );
  const scriptMatch = scriptRe.exec(html);
  const scriptText = scriptMatch ? scriptMatch[1] : null;

  return {
    documentElement: { lang, dir },
    getElementById(id) {
      if (id === HYDRATION_SCRIPT_ID && scriptText !== null) {
        return { textContent: scriptText };
      }
      return null;
    },
    getSlotElement(name) {
      return slotMap.get(name) || null;
    },
    setSlotText(name, value) {
      const el = slotMap.get(name);
      if (el) {
        el.textContent = value;
        el.mutations += 1;
      }
    },
    snapshotSlots() {
      const snap = {};
      for (const [k, v] of slotMap.entries()) {
        snap[k] = v.textContent;
      }
      return Object.freeze(snap);
    },
    totalSlotMutations() {
      let total = 0;
      for (const v of slotMap.values()) total += v.mutations;
      return total;
    },
  };
}

function readHydrationScript(doc) {
  const el = doc.getElementById(HYDRATION_SCRIPT_ID);
  if (!el || !el.textContent) return null;
  return JSON.parse(el.textContent);
}

function readDocSlots(doc) {
  if (typeof doc.snapshotSlots === "function") {
    return doc.snapshotSlots();
  }
  const snap = {};
  if (typeof doc.querySelectorAll === "function") {
    for (const el of doc.querySelectorAll("[data-i18n-slot]")) {
      snap[el.getAttribute("data-i18n-slot")] = el.textContent;
    }
  }
  return Object.freeze(snap);
}

function writeDocSlot(doc, name, value) {
  if (typeof doc.setSlotText === "function") {
    doc.setSlotText(name, value);
    return;
  }
  if (typeof doc.querySelector === "function") {
    const el = doc.querySelector(`[data-i18n-slot="${name}"]`);
    if (el) el.textContent = value;
  }
}

/**
 * Hydrates a server-rendered document on the client host.
 *
 * - Preserves server-rendered text, `lang`, and `dir` untouched whenever contract
 *   version, host capabilities, resolved options, host data fingerprint, or rendered
 *   slot text differs from the server render (preventing hydration drift).
 * - Surfaces explicit structured mismatch diagnostics.
 */
export function hydratePage({ document, html, adapter, catalog, wasmBridge = null }) {
  const doc = document || parseSsrHtmlDocument(html);
  const serverState = readHydrationScript(doc);
  if (!serverState || serverState.schema !== HYDRATION_SCHEMA_ID) {
    throw new I18nHostError("InvalidInput", "Missing or invalid trout.i18n.hydration.v1 payload");
  }

  const ssrDomSlots = readDocSlots(doc);
  const domLang = doc.documentElement ? doc.documentElement.lang : "";
  const domDir = doc.documentElement ? doc.documentElement.dir : "";

  let clientCtx;
  try {
    clientCtx = adapter.createRequestContext({
      locale: serverState.locale,
      timeZone: serverState.time_zone,
      calendar: serverState.calendar,
      numberingSystem: serverState.numbering_system,
      currency: serverState.page_model.currency,
    });
  } catch (err) {
    const errorCode = err instanceof I18nHostError ? err.code : "UnsupportedFeature";
    return Object.freeze({
      status: "preserved_ssr",
      reason: "client_capability_probe_failed",
      compatibilityCode: COMPAT_CAPABILITY_MISMATCH,
      errorCode,
      errorMessage: err.message,
      mismatches: Object.freeze([{ kind: "probe_error", code: errorCode, message: err.message }]),
      lang: domLang,
      dir: domDir,
      slots: ssrDomSlots,
      serverState,
      clientCapabilities: null,
      clientFingerprint: null,
      cacheStats: adapter.cacheStats(),
    });
  }

  const compat = checkHydrationCompatibility(serverState, clientCtx, wasmBridge);
  if (!compat.compatible) {
    return Object.freeze({
      status: "preserved_ssr",
      reason: compat.reason,
      compatibilityCode: compat.code,
      mismatches: compat.mismatches,
      lang: domLang,
      dir: domDir,
      slots: ssrDomSlots,
      serverState,
      clientCapabilities: clientCtx.capabilities,
      clientFingerprint: clientCtx.hostDataFingerprint,
      cacheStats: adapter.cacheStats(),
    });
  }

  const rendered = renderPageSlots({
    adapter,
    catalog,
    requestContext: clientCtx,
    pageModel: serverState.page_model,
    wasmBridge,
  });

  // Verify zero slot drift even when fingerprints matched; preserve SSR on any discrepancy.
  const driftedSlots = [];
  for (const [slotName, ssrText] of Object.entries(serverState.ssr_slots)) {
    const clientText = rendered.slots[slotName];
    if (clientText !== ssrText || ssrDomSlots[slotName] !== ssrText) {
      driftedSlots.push({
        slot: slotName,
        serverText: ssrText,
        domText: ssrDomSlots[slotName],
        clientText,
      });
    }
  }
  if (
    driftedSlots.length > 0 ||
    domLang !== serverState.locale ||
    domDir !== serverState.dir
  ) {
    if (serverState.preserve_ssr_on_mismatch) {
      return Object.freeze({
        status: "preserved_ssr",
        reason: "slot_drift_detected",
        compatibilityCode: COMPAT_DATA_MISMATCH,
        mismatches: Object.freeze(driftedSlots),
        lang: domLang,
        dir: domDir,
        slots: ssrDomSlots,
        serverState,
        clientCapabilities: clientCtx.capabilities,
        clientFingerprint: clientCtx.hostDataFingerprint,
        cacheStats: adapter.cacheStats(),
      });
    }
  }

  // Host pair verified identical: attach hydrated state cleanly (DOM text stays identical).
  for (const [slotName, text] of Object.entries(rendered.slots)) {
    if (ssrDomSlots[slotName] !== text) {
      writeDocSlot(doc, slotName, text);
    }
  }

  return Object.freeze({
    status: "hydrated",
    reason: "match",
    compatibilityCode: COMPAT_MATCH,
    mismatches: Object.freeze([]),
    lang: domLang,
    dir: domDir,
    locale: clientCtx.locale,
    calendar: clientCtx.calendar,
    numberingSystem: clientCtx.numberingSystem,
    timeZone: clientCtx.timeZone,
    slots: rendered.slots,
    pluralCategory: rendered.pluralCategory,
    clientCapabilities: clientCtx.capabilities,
    clientFingerprint: clientCtx.hostDataFingerprint,
    cacheStats: adapter.cacheStats(),
  });
}

/**
 * Lazy entrypoint for multi-page apps: inspects the DOM for #trout-i18n-hydration
 * BEFORE initializing any adapter, catalog, or Intl formatter so unrelated pages
 * pay zero i18n initialization cost.
 */
export function hydratePageIfPresent({ document, html, getAdapter, getCatalog, getWasmBridge = null }) {
  const doc = document || parseSsrHtmlDocument(html);
  if (!doc.getElementById(HYDRATION_SCRIPT_ID)) {
    return Object.freeze({
      status: "skipped_no_i18n",
      adapterInitialized: false,
      catalogInitialized: false,
    });
  }
  const adapter = getAdapter();
  const catalog = getCatalog();
  const wasmBridge = typeof getWasmBridge === "function" ? getWasmBridge() : null;
  return hydratePage({ document: doc, adapter, catalog, wasmBridge });
}

/**
 * Splits `text` into extended grapheme clusters using ECMA-402 `Intl.Segmenter`
 * (lazy: constructs no segmenter until invoked).
 */
export function segmentGraphemes(locale, text, intl = globalThis.Intl) {
  const s = String(text);
  if (intl && typeof intl.Segmenter === "function") {
    const seg = new intl.Segmenter(locale, { granularity: "grapheme" });
    return [...seg.segment(s)].map((item) => ({
      segment: item.segment,
      start: item.index,
      end: item.index + item.segment.length,
    }));
  }
  // Fallback when Intl.Segmenter is absent: code-point boundaries (never splits surrogate pairs).
  const out = [];
  let idx = 0;
  for (const ch of s) {
    out.push({ segment: ch, start: idx, end: idx + ch.length });
    idx += ch.length;
  }
  return out;
}

/**
 * Returns sorted valid UTF-16 grapheme cluster boundary offsets `[0, ..., text.length]`.
 */
export function graphemeBoundaries(locale, text, intl = globalThis.Intl) {
  const s = String(text);
  const clusters = segmentGraphemes(locale, s, intl);
  const bounds = [0];
  for (const c of clusters) {
    bounds.push(c.end);
  }
  return bounds;
}

/**
 * Snaps an arbitrary UTF-16 offset to a valid grapheme boundary so caret, selection,
 * and IME composition spans never bisect surrogate pairs, combining marks, ZWJ emoji,
 * regional-indicator flags, or Indic clusters.
 */
export function snapOffsetToGrapheme(locale, text, utf16Offset, bias = "floor", intl = globalThis.Intl) {
  const s = String(text);
  const clamped = Math.max(0, Math.min(s.length, Math.trunc(Number(utf16Offset) || 0)));
  const bounds = graphemeBoundaries(locale, s, intl);
  let lo = 0;
  let hi = s.length;
  for (const b of bounds) {
    if (b === clamped) return b;
    if (b < clamped) lo = b;
    if (b > clamped) {
      hi = b;
      break;
    }
  }
  return bias === "ceil" ? hi : lo;
}

/**
 * Moves a text caret by `delta` extended grapheme clusters (negative = backward,
 * positive = forward) starting from `utf16Offset`.
 */
export function moveCaretByGrapheme(locale, text, utf16Offset, delta, intl = globalThis.Intl) {
  const s = String(text);
  const bounds = graphemeBoundaries(locale, s, intl);
  const snapped = snapOffsetToGrapheme(locale, s, utf16Offset, delta > 0 ? "ceil" : "floor", intl);
  const idx = bounds.indexOf(snapped);
  const nextIdx = Math.max(0, Math.min(bounds.length - 1, idx + Math.trunc(delta)));
  return bounds[nextIdx];
}

/**
 * Clamps a selection or IME composition `[anchor, focus]` pair to valid extended
 * grapheme cluster boundaries.
 */
export function clampSelectionToGraphemes(locale, text, anchor, focus, intl = globalThis.Intl) {
  const a = snapOffsetToGrapheme(locale, text, anchor, "floor", intl);
  const f = snapOffsetToGrapheme(locale, text, focus, focus >= anchor ? "ceil" : "floor", intl);
  return Object.freeze({
    anchor: a,
    focus: f,
    start: Math.min(a, f),
    end: Math.max(a, f),
    selectedText: String(text).slice(Math.min(a, f), Math.max(a, f)),
  });
}

/**
 * Locale-aware line wrapper supporting both space-delimited scripts and unspaced
 * CJK / Japanese text via `Intl.Segmenter` word + grapheme fallback.
 *
 * Fixes the space-only `text.split(" ")` overflow defect on unspaced Japanese text
 * without splitting surrogate pairs or extended grapheme clusters.
 */
export function wrapTextLocaleAware(locale, text, widthOf, maxW, intl = globalThis.Intl) {
  const s = String(text);
  if (!(maxW > 0) || widthOf(s) <= maxW + 0.01) {
    return [s];
  }
  let tokens;
  if (intl && typeof intl.Segmenter === "function") {
    const wordSeg = new intl.Segmenter(locale, { granularity: "word" });
    tokens = [...wordSeg.segment(s)].map((seg) => seg.segment);
  } else {
    tokens = segmentGraphemes(locale, s, intl).map((g) => g.segment);
  }

  const lines = [];
  let cur = "";
  for (const rawTok of tokens) {
    // Skip leading ASCII spaces when starting a fresh wrapped line.
    const tok = cur.length === 0 ? rawTok.replace(/^ +/, "") : rawTok;
    if (tok.length === 0) continue;
    const candidate = cur + tok;
    if (widthOf(candidate) <= maxW + 0.01) {
      cur = candidate;
      continue;
    }
    if (cur.length > 0) {
      lines.push(cur.replace(/ +$/, ""));
      cur = tok.replace(/^ +/, "");
      if (widthOf(cur) <= maxW + 0.01) {
        continue;
      }
    }
    // Single token wider than maxW (e.g. long unspaced word or narrow container):
    // break cleanly on extended grapheme cluster boundaries.
    const clusters = segmentGraphemes(locale, cur || tok, intl).map((g) => g.segment);
    cur = "";
    for (const g of clusters) {
      if (cur.length > 0 && widthOf(cur + g) > maxW + 0.01) {
        lines.push(cur);
        cur = g;
      } else {
        cur += g;
      }
    }
  }
  if (cur.length > 0 || lines.length === 0) {
    lines.push(cur.replace(/ +$/, ""));
  }
  return lines;
}

