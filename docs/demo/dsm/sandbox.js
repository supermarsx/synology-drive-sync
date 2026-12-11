/* Replace DSM/WebAPI transport with the repository's fictional read-only fixture. */
(() => {
  'use strict';
  const base = window.__SDSYNC_DEMO_SNAPSHOT__;
  const json = (value,status=200) => new Response(JSON.stringify(value),{
    status,headers:{'content-type':'application/json; charset=utf-8','cache-control':'no-store'},
  });
  const denied = () => json({schema:'sdsync.dsm-error.v1',ok:false,
    code:'demo_read_only',message:'This public demo does not connect to DSM.',status:403},403);
  const started = Date.now();
  function updateClock(value, offset) {
    if (Array.isArray(value)) return value.map(item=>updateClock(item,offset));
    if (value && typeof value==='object')return Object.fromEntries(Object.entries(value).map(([key,v])=>[
      key, typeof v==='number' && v>0 && key.endsWith('_epoch') ? v+offset : updateClock(v,offset),
    ]));
    return value;
  }
  window.fetch = async (input, init) => {
    const request = input instanceof Request ? input : undefined;
    const url = new URL(request?.url ?? input, location.href);
    const method = (init?.method ?? request?.method ?? 'GET').toUpperCase();
    if (url.origin!==location.origin || method!=='GET')return denied();
    if (url.pathname==='/webapi/entry.cgi' && url.searchParams.get('api')==='SYNO.API.Auth' && url.searchParams.get('method')==='token') {
      return json({success:true,data:{synotoken:'demo-local-only'}});
    }
    if (url.pathname!=='/webman/3rdparty/synology-drive-sync/api.cgi')return denied();
    const kind = url.searchParams.get('action');
    if (kind==='snapshot'){
      const model=updateClock(base,Math.floor(started/1000)-base.generated_at_epoch);
      model.generated_at_epoch=Math.floor(Date.now()/1000);
      model.capabilities={mutations:false,secrets:false,write_test:false};
      return json(model);
    }
    if (kind==='activity')return json({schema:'sdsync.dsm-activity.v1',ok:true,events:[]});
    if (kind==='logs')return json({schema:'sdsync.dsm-logs.v1',ok:true,lines:[]});
    if (kind==='csrf'){
      const t=Math.floor(Date.now()/1000);
      return json({schema:'sdsync.dsm-csrf.v1',ok:true,csrf_token:`v1.${t}.${t+300}.demo.demo`});
    }
    return denied();
  };
})();
