import {chromium} from 'playwright-core';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
const html=readFileSync(new URL('../static/dashboard.html', import.meta.url),'utf8');
const browser=await chromium.launch();
try{
for(const language of ['fr-FR','en-US']){
const page=await browser.newPage({locale:language, viewport:{width:1150,height:840}});
page.setDefaultTimeout(4500);
const messages=[];
page.on('pageerror',e=>{ messages.push(e.message); console.error(e.message,e.stack?.slice(0,200)) });
const g=[{id:'design',name:'Design'},{id:'agents',name:'Agents'},{id:'business',name:'Business'}];
const config={pluginSwitches:{}},items=[
{kind:'plugin',name:'impeccable',label:'Impeccable',description:'UI · Audit',routed:true,suggestion:'design'},
{kind:'plugin',name:'design',label:'Design',description:language==='fr-FR'?'Composants et styles':'Components and styles',routed:true,suggestion:'design'},
{kind:'plugin',name:'garde-fous',label:'Garde-fous',protected:true,routed:true,suggestion:'agents'},
{kind:'plugin',name:'sales',label:'Sales',routed:true,suggestion:'business'},
{kind:'skill',name:'audit',description:'<b>Audit</b>',suggestion:'design'},
{kind:'rule',name:'AGENTS.md#Writing',label:'Writing',suggestion:'agents'}];
let rev=1;
await page.addInitScript(()=>{localStorage.setItem('mcphub_session','test');document.cookie='mcp_welcomed=1;path=/'});
await page.route('**/*',async r=>{
const req=r.request(),path=new URL(req.url()).pathname;
if(path==='/')return r.fulfill({contentType:'text/html',body:html});
if(path==='/api/settings'&&req.method()==='PUT'){
assert.equal(req.headers()['x-config-revision'],String(rev));rev++;
for(const [field,patch] of Object.entries(req.postDataJSON())){
  config[field]??={};
  for(const [k,v] of Object.entries(patch)){if(v===null)delete config[field][k];else config[field][k]=v}
}
return r.fulfill({json:{ok:true}});
}
if(path==='/api/stats')return r.fulfill({status:503,json:{error:'No observations available'}});
const routes={
'/api/settings/view':{confirmations:['server_add','server_remove','server_enable'].map(tool=>({tool,editable:true})),revision:String(rev),securityKeys:[],codeMode:{enabled:false},permissions:{},registry:{},stats:{},sandbox:{},audit:{},toolSecurity:{},health:{},agents:{},telemetry:{},autoUpdate:{},cache:{},preload:'none',mode:'discover'},
'/api/servers':{servers:[{name:'example',status:'cached',tools:1,category:'agents',resolvedCategory:'agents',toolNames:[]}],settings:config,totalTools:1,cacheExists:true,categories:g,revision:String(rev)},
'/api/guardrails':{mode:'auto',servers:[{server:'example',routes:[{id:'r-1',tool:'write',blocks:'example',effective:'auto'}],brought:[]}]},
'/api/catalogue':{items},'/api/agents/profiles':{projects:[{root:'/tmp/App',names:['MonApp']}]},'/api/agents/status':{tools:[{id:'codex',name:'Codex'},{id:'cursor',name:'Cursor'}]},
'/api/catalog':{services:[]}
};
return r.fulfill({json:routes[path]||{}});
});
await page.goto('http://127.0.0.1/');
const el=s=>page.locator(s);
await el('[data-view=catalogue]').click();
const check=el('#catalog-list input[data-plugin=impeccable]');
await check.waitFor();
assert.equal(await el('#view-catalogue select#catalog-app').count(),0);
assert.equal(await el('#catalog-list input[data-plugin=garde-fous]').count(),0);
assert.equal(await el('#catalog-tabs button').count(),5);
assert.equal(await el('#view-catalogue #catalog-project').count(),0);
if(process.env.MCPHUB_SHOTS)await page.screenshot({path:language+'.png'});
await check.uncheck();
await page.waitForFunction(()=>settings.pluginSwitches.impeccable?.['*']?.['*']===false);
await el('#catalog-search').fill('impec');
assert.equal(await el('#catalog-list .catalog-row').count(),1);
await el('#catalog-search').clear();
await el('#catalog-list select[data-name=impeccable]').selectOption('business');
await page.waitForFunction(()=>settings.pluginCategories?.impeccable==='business');
for(const kind of ['skill','server','rule','guardrail','plugin']){
await el('#catalog-tabs [data-kind='+kind+']').click();
assert.ok(await el('#catalog-list .catalog-row').count()>0,kind);
}
await page.setViewportSize({width:390,height:844});
if(process.env.MCPHUB_SHOTS)await page.screenshot({path:language+'-narrow.png'});
assert.ok(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth),'overflow');
assert.ok(await el('#catalog-tabs').evaluate(nav=>nav.scrollWidth<=nav.clientWidth),'tabs overflow');
await page.setViewportSize({width:1150,height:840});
await el('[data-view=settings]').click();
await el('#catalog-exceptions').click();
const scoped=el('#catalog-overrides input[data-plugin=impeccable]');
await el('#catalog-app').selectOption('cursor');
await scoped.check();
await page.waitForFunction(()=>settings.pluginSwitches.impeccable?.['*']?.cursor===true&&!catalogBusy);
await el('#catalog-app').selectOption('codex');
assert.equal(await scoped.isChecked(),false);
await el('#catalog-project').selectOption('/tmp/App');
assert.equal(await scoped.isChecked(),false);
await scoped.check();
await page.waitForFunction(()=>settings.pluginSwitches.impeccable?.['/tmp/App']?.codex===true&&!catalogBusy);
if(process.env.MCPHUB_SHOTS)await page.screenshot({path:language+'-settings.png'});
await el('#catalog-overrides button[data-plugin=impeccable]').click();
await page.waitForFunction(()=>!settings.pluginSwitches.impeccable['/tmp/App']&&!catalogBusy);
assert.equal(await scoped.isChecked(),false);
assert.deepEqual(messages,[]);assert.ok(!(await el('#settings-body').innerText()).includes('Settings unavailable'),await el('#settings-body').innerText());
await page.close();
}
}finally{await browser.close()}