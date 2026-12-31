// Never let a document name the host API, local address literals, nonstandard
// ports, credentials or arbitrary schemes. The broker never follows redirects.
export function permittedTarget(value:unknown, host=location.hostname):URL|undefined {
  if (typeof value!=='string' || value.length>4096) return;
  try {
    const url=new URL(value);
    const name=url.hostname;
    if (url.protocol==='https:' && !url.username && !url.password && !url.port && name!==host &&
        /^(?:[a-z0-9-]+\.)+[a-z]{2,}$/.test(name) &&
        !/\.(?:localhost|local|internal|lan|home|localdomain|arpa|onion)$/.test(name)) return url;
  } catch { /* Unsupported URLs are unavailable in previews. */ }
}
