// calc: safe arithmetic evaluation in the tentacle JS sandbox (whitelist-validated, deterministic).
// Only digits and + - * / ( ) . % ^ whitespace may be evaluated. No host APIs are used.
(() => {
  const p = globalThis.__tentacle_params__ || {};
  const expr = String(p.expression || p.expr || '').trim();
  if (!/^[0-9+\-*/().%^ \t]+$/.test(expr) || expr.length > 200) {
    return JSON.stringify({ ok: false, error: 'expression not allowed' });
  }

  function evalInt(s) {
    let i = 0;
    const skip = () => { while (s[i] === ' ' || s[i] === '\t') i++; };
    function parseExpr() {
      let v = parseTerm();
      for (;;) {
        skip();
        if (s[i] === '+') { i++; v += parseTerm(); }
        else if (s[i] === '-') { i++; v -= parseTerm(); }
        else return v;
      }
    }
    function parseTerm() {
      let v = parseFactor();
      for (;;) {
        skip();
        if (s[i] === '*') { i++; v *= parseFactor(); }
        else if (s[i] === '%') { i++; v %= parseFactor(); }
        else return v;
      }
    }
    function parseFactor() {
      skip();
      if (s[i] === '+') { i++; return parseFactor(); }
      if (s[i] === '-') { i++; return -parseFactor(); }
      const base = parsePrimary();
      skip();
      if (s[i] === '^' || (s[i] === '*' && s[i + 1] === '*')) {
        i += s[i] === '^' ? 1 : 2;
        const exp = parseFactor();
        if (exp < 0n) throw new Error('negative exponent');
        let r = 1n, b = base, n = exp;
        while (n > 0n) {
          if (n & 1n) r *= b;
          b *= b;
          n >>= 1n;
        }
        return r;
      }
      return base;
    }
    function parsePrimary() {
      skip();
      if (s[i] === '(') {
        i++;
        const v = parseExpr();
        skip();
        if (s[i] !== ')') throw new Error('unbalanced parenthesis');
        i++;
        return v;
      }
      const start = i;
      while (i < s.length && /[0-9]/.test(s[i])) i++;
      if (start === i) throw new Error('unexpected token');
      return BigInt(s.slice(start, i));
    }
    const v = parseExpr();
    skip();
    if (i !== s.length) throw new Error('unexpected token');
    return v.toString();
  }

  function evalFloat(s) {
    let i = 0;
    const skip = () => { while (s[i] === ' ' || s[i] === '\t') i++; };
    function parseExpr() {
      let v = parseTerm();
      for (;;) {
        skip();
        if (s[i] === '+') { i++; v += parseTerm(); }
        else if (s[i] === '-') { i++; v -= parseTerm(); }
        else return v;
      }
    }
    function parseTerm() {
      let v = parseFactor();
      for (;;) {
        skip();
        if (s[i] === '*') { i++; v *= parseFactor(); }
        else if (s[i] === '/') { i++; v /= parseFactor(); }
        else if (s[i] === '%') { i++; v %= parseFactor(); }
        else return v;
      }
    }
    function parseFactor() {
      skip();
      if (s[i] === '+') { i++; return parseFactor(); }
      if (s[i] === '-') { i++; return -parseFactor(); }
      const base = parsePrimary();
      skip();
      if (s[i] === '^' || (s[i] === '*' && s[i + 1] === '*')) {
        i += s[i] === '^' ? 1 : 2;
        return Math.pow(base, parseFactor());
      }
      return base;
    }
    function parsePrimary() {
      skip();
      if (s[i] === '(') {
        i++;
        const v = parseExpr();
        skip();
        if (s[i] !== ')') throw new Error('unbalanced parenthesis');
        i++;
        return v;
      }
      const start = i;
      while (i < s.length && /[0-9.]/.test(s[i])) i++;
      if (start === i) throw new Error('unexpected token');
      const v = Number(s.slice(start, i));
      if (!Number.isFinite(v)) throw new Error('invalid number');
      return v;
    }
    const v = parseExpr();
    skip();
    if (i !== s.length) throw new Error('unexpected token');
    if (!Number.isFinite(v)) throw new Error('non-finite result');
    return (/\//.test(s) || /\./.test(s)) && Number.isInteger(v) ? v.toFixed(1) : String(v);
  }

  try {
    const intOnly = /^[0-9+\-*%^ ()]+$/.test(expr) && !expr.includes('/') && !expr.includes('.');
    let out;
    if (intOnly) {
      try { out = evalInt(expr); }
      catch (e) {
        if (!String(e && e.message || e).includes('negative exponent')) throw e;
        out = evalFloat(expr);
      }
    } else {
      out = evalFloat(expr);
    }
    return JSON.stringify({ ok: true, result: out });
  } catch (e) {
    return JSON.stringify({ ok: false, error: String(e && e.message || e) });
  }
})()
