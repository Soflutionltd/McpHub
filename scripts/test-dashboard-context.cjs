const {chromium}=require(process.env.PW || 'playwright');
const assert=require('node:assert/strict');
const fs=require('node:fs');
const out=process.env.MCPHUB_SHOTS;
if(out)fs.mkdirSync(out,{recursive:true});
(async()=>{
 const browser=await chromium.launch({channel:'chrome',headless:true});
 try {
 const page=await browser.newPage({locale:process.env.MCPHUB_TEST_LOCALE||'fr-FR',viewport:{width:1140,height:850}});
 page.setDefaultTimeout(20000);
 const errors=[];
 page.on('pageerror',e=>errors.push(e.stack));
 const data={revision:'first',categories:[{id:'code',name:'Code'},{id:'design',name:'Design'},{id:'agents',name:'Agents et IA'}],settings:{skillCategories:{'one:alpha':'design'}},servers:[{name:'example',status:'cached',env:{},args:[],tools:2,toolNames:['build','test'],suggestion:'design',resolvedCategory:'code'},{name:'unknown',env:{},args:[],tools:0,toolNames:[]},{name:'sleeper',disabled:true,env:{},args:[],tools:0,toolNames:[],suggestion:'design'}],totalTools:2};
 const catalog={available:true,categoryRevision:data.revision,items:[{type:'skill',origin:'plugin',name:'one:alpha',resolvedCategory:'design',description:'A test plugin',frontCategory:'code'},{type:'skill',origin:'plugin',name:'two:alpha',resolvedCategory:'code',description:'A second plugin',frontCategory:'code',suggestion:'design'},{type:'rule',name:'AGENTS.md',origin:'perso'}]};
 const status={agents_dir:'/example/agents',set_up:true,tools:[{id:'codex',name:'Codex',wired:true,contents:[{kind:'skills',state:'documented'}]}],hook_inventory:[{plugin:'demo',summary:{before:2,other:1}}]};
 let stale=false;
 await page.route('**/*',async r=>{
  const u=new URL(r.request().url()).pathname;
  if(u==='/')return r.fulfill({path:'static/dashboard.html',contentType:'text/html'});
  if(u==='/brands.js')return r.fulfill({path:'static/brands.js',contentType:'text/javascript'});
  if(u==='/api/guardrails'||u==='/api/guardrails/rule'){
   if(r.request().method()!=='GET')data.revision+='-guard';
   return r.fulfill({json:{ok:true,servers:[],engine:true,mode:'auto'}});
  }
  if(r.request().method()==='PUT'){
   assert.equal(r.request().headers()['x-config-revision'],data.revision);
   if(stale)return r.fulfill({status:409,json:{error:'Configuration changed. Reload before saving.'}});
   const patch=r.request().postDataJSON();data.revision+='-saved';if(patch.stats)data.settings.stats={...data.settings.stats,...patch.stats};
   if(patch.skillCategories)Object.assign(data.settings.skillCategories,patch.skillCategories);
  }
  return r.fulfill({json:({'/api/settings/view':{revision:data.revision,...data.settings},'/api/quality':{totals:{durations:{},attempts:0,searches:0},tools:[],days:[],context:{cursor:{instructions:3,rules:2}},monitor:[{expanded:false,n:64,medianUs:1700,tokens:450,empty:7,alerts:['empty']},{expanded:true,n:0,alerts:[]}]},'/api/stats':{today:'2026-12-14',days:{}},'/api/servers':data,'/api/skills':catalog,'/api/agents/status':status})[u]||{}});
 });
 await page.addInitScript(()=>localStorage.setItem('mcphub_session','fixture'));
 await page.goto('http://127.0.0.1:48921/');
 async function shot(view,selector){
  await page.locator(selector+' .group-block').first().waitFor();
  if(out)await page.locator(selector).screenshot({path:out+'/'+view+'.png'});
  console.log(view,await page.locator(selector+' .group-block summary').allTextContents());
 }
 await page.locator('#welcome-modal button').last().click();
 assert.equal(await page.locator('#server-groups label option').first().textContent(), (process.env.MCPHUB_TEST_LOCALE||'fr').startsWith('fr')?'Toutes':'All');
 await shot('servers','#server-grid');
 assert.equal(await page.evaluate(()=>groupId('server',servers.find(x=>x.name==='example'))),'code');
 await page.locator('#server-groups label select').selectOption('design');
 assert.match(await page.locator('#server-grid').innerText(),/Aucun serveur actif|No active servers/);
 await page.locator('#server-grid button').click();
 await page.locator('#server-groups label select').selectOption('*');
 await shot('disabled','#server-grid');
 await page.click('[data-view="skills"]');await shot('skills','#skill-list');
 assert.equal(await page.locator('#skill-list .group-block').count(),2);
 await page.locator('#agent-groups label select').selectOption('code');
 assert.equal(await page.locator('#skill-list .row').count(),1);
 await page.locator('#agent-groups label select').selectOption('*');
 await page.locator('select[data-name="one:alpha"]').selectOption('code');
 await page.waitForFunction(()=>document.querySelectorAll('#skill-list .group-block').length===1);
 await page.click('[data-view="rules"]');await shot('rules','#skill-list');
 await page.click('[data-view="stats"]');await page.waitForFunction(()=>priceRevision===serverRevision);
 await page.evaluate(async()=>{await statsSavePrice('Test',12);await savingsSave({turns:5})});
 assert.equal(data.settings.stats.turnsPerConversation,5);
 assert.equal(data.settings.stats.inputPricePerMTok,12);
 await page.evaluate(async()=>{
   await guardrailSave('all','auto');
   await api('POST','/api/guardrails/rule',{});
   await api('DELETE','/api/guardrails/rule',{id:'demo'});
 });
 assert.equal(await page.evaluate(()=>serverRevision),data.revision);
 console.log('consecutive writes OK');
 await page.click('#stats-tab-measures');
 await page.locator('#context-measures').waitFor();
 assert.match(await page.locator('#context-measures .is-bad').innerText(),/Hausse détectée|Increase detected/);
 if(out)await page.locator('#context-measures').screenshot({path:out+'/monitor.png'});
 await page.click('[data-view="rules"]');await page.locator('#skill-list .group-block').first().waitFor();
 stale=true;await page.locator('select[data-name="AGENTS.md"]').selectOption('design');
 await page.locator('#config-conflict').waitFor();
 console.log('alerts',errors);assert.deepEqual(errors,[]);
 }finally{await browser.close()}
})().catch(e=>{console.error(e.stack);process.exitCode=1});