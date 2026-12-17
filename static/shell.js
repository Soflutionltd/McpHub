const hubLabels={"overview":"Dashboard","catalogue":"Catalog","servers":"Servers","library":"Library","tools":"Tools","skills":"Skills","rules":"Rules","subagents":"Subagents","plugins":"Plugins","enforced":"Enforced settings","clients":"Client accounts","remote":"Remote access","stats":"Statistics","logs":"Logs","settings":"Settings"};
const hubIcons={"tools":"<svg width=\"18\" height=\"18\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.7\" stroke-linecap=\"round\" stroke-linejoin=\"round\" aria-hidden=\"true\"><path d=\"M14 6a5 5 0 0 0-5 7l-6 6 2 2 6-6a5 5 0 0 0 7-5l-3 3-4-4z\"/></svg>","servers":"<svg width=\"18\" height=\"18\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.7\" stroke-linecap=\"round\" stroke-linejoin=\"round\" aria-hidden=\"true\"><path d=\"M3 4h18v6H3zM3 14h18v6H3zM7 7h.2M7 17h.2\"/></svg>","stats":"<svg width=\"18\" height=\"18\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.7\" stroke-linecap=\"round\" stroke-linejoin=\"round\" aria-hidden=\"true\"><path d=\"M4 19V9m5 10V4m6 15v-7m5 7V7\"/></svg>","subagents":"<svg width=\"18\" height=\"18\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.7\" stroke-linecap=\"round\" stroke-linejoin=\"round\" aria-hidden=\"true\"><path d=\"M6 3a3 3 0 1 0 .1 0M18 15a3 3 0 1 0 .1 0M6 9v9h9M6 12c7 0 12-1 12-8m-3 3 3-3 3 3\"/></svg>","menu":"<svg width=\"18\" height=\"18\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.7\" stroke-linecap=\"round\" stroke-linejoin=\"round\" aria-hidden=\"true\"><path d=\"M3 6h18M3 12h18M3 18h18\"/></svg>","fold":"<svg width=\"18\" height=\"18\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.7\" stroke-linecap=\"round\" stroke-linejoin=\"round\" aria-hidden=\"true\"><path d=\"M3 4h18v16H3zM9 4v16\"/></svg>"};

const narrow=matchMedia('(max-width:900px)');
const systemDark=matchMedia('(prefers-color-scheme: dark)');
function pref(key,value){
  try{if(value!==undefined)localStorage.setItem('hub.'+key,value);return localStorage.getItem('hub.'+key)}
  catch{if(value!==undefined)notify('This browser cannot save preferences.','danger');return null}
}
function setTheme(choice){
  if(choice)pref('theme',choice);
  const mode=choice||pref('theme')||'system';
  document.documentElement.dataset.theme=mode==='system'?(systemDark.matches?'dark':'light'):mode;
  document.querySelectorAll('[data-theme-choice]').forEach(button=>button.setAttribute('aria-pressed',String(button.dataset.themeChoice===mode)));
}
function railState(open){
  const mobile=narrow.matches;
  document.body.classList.toggle('rail-open',mobile&&open);
  document.getElementById('rail-scrim').hidden=!(mobile&&open);
  document.getElementById('toggle-rail').setAttribute('aria-expanded',String(mobile?open:!document.body.classList.contains('is-mini')));
  document.getElementById('toggle-rail').innerHTML=mobile?hubIcons.menu:hubIcons.fold;
  for(const area of document.querySelectorAll('.hub-head,main,.skip'))area.inert=mobile&&open;
  if(mobile&&open)document.querySelector('#rail [aria-current=page]')?.focus();
}
function toggleRail(){
  if(!narrow.matches){
    pref('collapsed',String(document.body.classList.toggle('is-mini')));
    railState(false);
  }else if(document.body.classList.contains('rail-open')){
    railState(false);document.getElementById('toggle-rail').focus();
  }else railState(true);
}
function route(view,initial=false){
  if(!VIEWS.includes(view))return;
  railState(false);
  const title=view==='folders'?folderBrowser.title():document.querySelector('[data-view="'+view+'"]')?.title||hubLabels[view];
  const destination=view==='folders'?folderBrowser.path():view;
  folderBrowser.backButton(view);
  document.getElementById('crumb').textContent=title;
  document.title=title+' · McpHub';
  document.getElementById('hub-panel').close();
  document.querySelectorAll('#rail [data-view]').forEach(button=>{
    if(button.dataset.view===view&&(view!=='folders'||button.dataset.kind===folderBrowser.kind()))button.setAttribute('aria-current','page');else button.removeAttribute('aria-current');
  });
  if(!initial&&location.hash!=='#'+destination)history.pushState(null,'','#'+destination);
  if(!initial){
    window.scrollTo(0,0);
    const section=document.getElementById('view-'+sectionOf(view));
    const focus=section.querySelector('h1')||section;
    focus.tabIndex=-1;focus.focus({preventScroll:true});
  }
  if(view==='overview')refreshOverview();
  if(view==='settings')loadBinaries();
  if(view==='servers'&&!catalogServices.length)fetchCatalog();
}
function restoreView(){
  const requested=location.hash.slice(1);
  if(requested.startsWith('folders/'))return folderBrowser.restore(requested);
  switchView(VIEWS.includes(requested)?requested:requested.startsWith('connect:')?'servers':'overview',true);
}
function bindShell(){
  if(!MCPHUB_SESSION)return;
  document.body.classList.toggle('is-mini',pref('collapsed')==='true');
  narrow.addEventListener('change',()=>railState(false));
  systemDark.addEventListener('change',()=>setTheme());
  setTheme();
  window.addEventListener('hashchange',()=>{if(!sessionRefused&&location.hash!=='#main-content')restoreView()});
  document.addEventListener('keydown',event=>{
    if(sessionRefused)return;
    const modal=document.querySelector('dialog[open]')||[...document.querySelectorAll('.overlay:not(.hidden)')].at(-1);
    const area=modal||(document.body.classList.contains('rail-open')?document.getElementById('rail'):null);
    if(!modal&&area&&event.key==='Escape'){event.preventDefault();toggleRail();return}
    if(event.key!=='Tab'||!area)return;
    const elements=[...area.querySelectorAll('button:not(:disabled),a[href],input:not(:disabled),select,textarea,summary,[tabindex="0"]')].filter(el=>el.getClientRects().length&&!el.inert);
    const first=elements[0],last=elements.at(-1);
    if(!first)return;
    if(!area.contains(document.activeElement)||document.activeElement===(event.shiftKey?first:last)){
      event.preventDefault();(event.shiftKey?last:first).focus();
    }
  });
  const targets=new WeakMap();
  const overlays=new MutationObserver(changes=>{
    for(const {target} of changes){
      if(target.classList.contains('hidden')){targets.get(target)?.focus();targets.delete(target)}
      else if(!targets.has(target)){
        targets.set(target,document.activeElement);
        if(!target.contains(document.activeElement))target.querySelector('input:not(:disabled),button:not(:disabled)')?.focus();
      }
    }
  });
  document.querySelectorAll('.overlay').forEach(area=>overlays.observe(area,{attributes:true,attributeFilter:['class']}));
  document.getElementById('hub-panel').addEventListener('click',event=>{if(event.target===event.currentTarget&&event.clientX<event.currentTarget.getBoundingClientRect().left)event.currentTarget.close()});
  folderBrowser.init();
  restoreView();
}
function stamp(seconds){
  if(!Number.isFinite(seconds)||seconds<=0)return 'Not recorded';
  return new Date(seconds*1000).toLocaleString(undefined,{dateStyle:'medium',timeStyle:'short'});
}
function serverState(server){
  if(server.disabled)return 'disabled';
  if(server.status==='error'||server.error)return 'failed';
  if(server.running===true)return 'running';
  if(server.status==='cached'){
    if(server.running===false&&server.command&&!server.url)return 'asleep';
    return 'indexed';
  }
  return 'pending';
}
function serverIssue(server){
  const message=String(server.error||'');
  if(/site_grant_or_subscription_required/i.test(message))return ['Site access or subscription required.','Review access','review'];
  if(/invalid_grant|authentification|unauthorized_client|not authenticated|invalid_client|connexion requise|api key is missing/i.test(message)){
    if(server.oauth?.capable)return ['Authorization refused. Sign in again.','Reconnect','oauth'];
    if(server.keys?.length===1)return ['Access token refused. Check the credential.','Replace token','token'];
    return ['Authentication refused. Check the configured credential.','Review','review'];
  }
  if(/127\.0\.0\.1|localhost|connection refused/i.test(message))return ['Local service unavailable. Check that the app is running.','Diagnose','review'];
  return ['The server did not start or could not be indexed.','Diagnose','review'];
}
function safeDetail(text){
  return String(text??'').replace(/https?:\/\/\S+/gi,'[URL]').replace(/(?:bearer|basic)\s+\S+/gi,'[credential]').replace(/(?:token|secret|password|api[_-]?key|authorization)["']*\s*[:=]\s*["']?[^,\s]+/gi,'[credential]').slice(0,800);
}
function problemEntry(server){
  const [title]=serverIssue(server);
  return `<div class="problem">${IC.alert}<span>${esc(title)}</span></div>`+detailBlock(server.error);
}
function detailBlock(message){
  return message?`<details class="technical"><summary>Technical details</summary><pre translate="no">${esc(safeDetail(message))}</pre></details>`:'';
}
let overviewInfo={},resourceSnapshot=null,resourceFailure='',connecting=false,liveSync=null,agentSummary=null;
const incidentMap=new Map();
const sourceFailures=new Map();
let overviewMarkup='';
function sourceState(source,ok,reason){
  if(ok)sourceFailures.delete(source);
  else {const previous=sourceFailures.get(source),now=Math.floor(Date.now()/1000);sourceFailures.set(source,{detail:safeDetail(reason),first:previous?.first??now,last:now,occurrences:(previous?.occurrences||0)+1})}
}
function updateSource(source,observations){
  const keys=new Set();
  for(const record of observations){
    const key=source+'/'+record.id;
    if(keys.has(key)){incidentMap.get(key).occurrences++;continue}
    keys.add(key);
    const previous=incidentMap.get(key),time=Math.floor(Date.now()/1000);
    incidentMap.set(key,{...record,key,first:previous?.first??record.when??time,last:record.when??time,
      occurrences:record.when&&previous?.last===record.when?previous.occurrences:(previous?.occurrences||0)+(record.total??1)});
  }
  for(const [key] of incidentMap)if(key.startsWith(source+'/')&&!keys.has(key))incidentMap.delete(key);
  paintHealth();
}
function syncIssues(status){
  const health=status?.sync_health;
  liveSync=health||null;
  const records=[];
  const errors=health?.errors??status?.sync_errors??[];
  const byMessage=new Map();
  for(const line of errors){
    const text=health?safeDetail(line):/claude.*(not found|executable)/i.test(String(line))?'Claude Code executable not found':'Previous synchronization error';
    byMessage.set(text,(byMessage.get(text)||0)+1);
  }
  for(const [text,total] of byMessage){
    const missing=/claude.*(not found|executable)/i.test(text);
    records.push({id:'sync-'+(missing?'cli':text.startsWith('Claude Code')?'plugins':text.startsWith('Agent catalog')?'catalog':'general'),name:missing?'Claude Code':'Agent sync',title:missing?'Executable not found. Check the configured path.':health?'Agent synchronization failed.':'Recorded sync error. Check the latest run.',detail:text,action:missing?'binary':'rules',label:'Review',level:'warn',when:health?.last_attempt,total});
  }
  if(health?.unavailable||status?.manifest_error)records.push({id:'manifest',name:'Agent state',title:'Cannot read the synchronization record.',detail:status.manifest_error,action:'rules',label:'Review',level:'bad'});
  if(health?.skipped)records.push({id:'skipped',name:'Skipped changes',title:`${plural(health.skipped,'item')} ${health.skipped===1?'was':'were'} preserved. Review conflicts before replacing any personal skills.`,detail:health.conflicts?.join('\n'),level:'warn',action:'rules',label:'Review',when:health.last_attempt});
  updateSource('sync',records);
}
function serverIssues(snapshot){
  overviewInfo=snapshot;
  document.querySelector('#hub-version span').textContent=snapshot.version?'v'+snapshot.version:'Releases';
  const issues=[];
  for(const entry of incidentMap.values()){
    const server=servers.find(server=>server.name===entry.name);
    if(entry.key.startsWith('servers/')&&server&&serverState(server)==='pending')issues.push({...entry,id:entry.id,total:0,when:entry.last});
  }
  issues.push(...servers.filter(server=>serverState(server)==='failed').map(server=>{
    const [title,label,action]=serverIssue(server);
    return {id:server.name+':'+title,name:server.name,title,label,action,detail:server.error,level:'bad'};
  }));
  for(const alert of (snapshot.securityAlerts||[])){
    issues.push({id:'security-'+JSON.stringify([alert.server,alert.tool,alert.reason||alert]),name:alert.tool||'Security alert',title:alert.server?'Tool quarantined on '+alert.server+'.':'Tool guard requires review.',detail:typeof alert==='string'?alert:[alert.reason,alert.since].filter(Boolean).join('\n'),label:'Review',level:'bad',critical:true,action:'guard'});
  }
  if(snapshot.unusedTenantSecrets?.length)issues.push({id:'tenant',name:'Client credentials',title:'Review unused client credentials.',action:'clients',level:'warn',label:'Review'});
  updateSource('servers',issues);
}
function openItems(){
  const priority=item=>item.critical?0:item.level==='bad'?1:2;
  const renewals=[...incidentMap.values()].filter(item=>item.action==='renew'&&tokenAlerts[item.index]?.service==='oauth'&&!tokenAlerts[item.index]?.tenant);
  return [...incidentMap.values()].filter(item=>!(item.action==='oauth'&&renewals.some(renewal=>tokenAlerts[renewal.index].var===item.name))).concat([...sourceFailures].map(([source,failure])=>({name:source,title:'Could not refresh this information.',...failure,key:'check/'+source,level:'warn',critical:['Guardrails','Credentials'].includes(source),label:'Retry',action:'retry'}))).sort((a,b)=>priority(a)-priority(b)||b.last-a.last);
}
function incidentRow(entry,expanded){
  const times=entry.first?`<p class="hub-note">${plural(entry.occurrences,'observation')} · First ${esc(stamp(entry.first))} · Last ${esc(stamp(entry.last))}</p>`:'';
  return `<div class="event"><i class="status-dot ${entry.level}" aria-hidden="true"></i><div class="event-content"><b translate="no">${esc(entry.name)}</b><p class="hub-note">${esc(entry.title)}</p>${expanded?times+detailBlock(entry.detail):''}</div><button type="button" class="btn" data-incident="${esc(entry.key)}" onclick="resolveIssue(this)">${esc(entry.label)}</button></div>`;
}
function resolveIssue(button){
  const issue=openItems().find(item=>item.key===button.dataset.incident);
  if(!issue)return;
  document.getElementById('hub-panel').close();
  const server=servers.find(server=>server.name===issue.name);
  switch(issue.action){
    case 'oauth':return hubOauth(issue.name);
    case 'token':if(server?.keys?.length===1)return hubKeyOpen(server.name,server.keys[0].var);break;
    case 'review':return openEdit(issue.name);
    case 'renew':return tokenAlertRenew(issue.index);
    case 'guard':return settingsOpenAt('settings-guardrails');
    case 'binary':return settingsOpenAt('agent-binaries');
    case 'clients':return switchView('clients');
    case 'retry':return refreshOverview();
    default:return switchView('rules');
  }
  notify('Server details changed. Refresh and try again.','danger');
}
function daemonState(){
  if(serversError)return ['bad','Unreachable'];
  if(!serversLoaded)return ['','Checking'];
  if(overviewInfo.daemon===false)return ['bad','Daemon offline'];
  if(openItems().length)return ['warn','Degraded'];
  return ['ok','Running'];
}
function paintHealth(){
  const button=document.getElementById('hub-status');
  if(!button||sessionRefused)return;
  const [tone,label]=daemonState(),items=openItems();
  const statusLabels={Unreachable:'Injoignable',Checking:'Vérification','Daemon offline':'Service hors ligne',Degraded:'À vérifier',Running:'En service'};
  button.dataset.level=tone;button.textContent=frenchUI?statusLabels[label]:label;
  const counter=document.getElementById('alert-count');
  counter.hidden=!items.length;counter.textContent=items.length;
  document.getElementById('alerts-trigger').setAttribute('aria-label',labelForLocale('Notifications en attente, '+items.length,'Notifications, '+items.length+' open'));
  const critical=items.filter(entry=>entry.critical);
  const notice=document.getElementById('critical-summary');
  if(notice)notice.innerHTML=critical.length?`<button class="critical" type="button" onclick="showHubPanel('alerts')">${esc(critical[0].name)} · ${plural(critical.length,'critical alert')} · Review</button>`:'';
  if(currentView==='overview'&&!connecting)paintOverview();
}
function healthLines(){
  return [['Daemon',serversError?'Unreachable':overviewInfo.daemon===false?'Offline':serversLoaded?'Running':'Checking'],['Last sync attempt',stamp(liveSync?.last_attempt)],['Last successful sync',stamp(liveSync?.last_success)],['Memory',resourceSnapshot?.daemon?.memoryMb==null?'Not available':Math.round(resourceSnapshot.daemon.memoryMb)+' MB'],['Average measured call',latency()]];
}
function showHubPanel(mode){
  const alerts=mode==='alerts';
  const panel=document.getElementById('hub-panel');
  document.getElementById('hub-panel-title').textContent=alerts?'Notifications':'Health';
  const items=openItems();
  document.getElementById('hub-panel-body').innerHTML=alerts?(items.map(entry=>incidentRow(entry,true)).join('')||'<p>No open notifications.</p>'):
    healthLines().map(([name,value])=>`<div class="line-pair"><span>${name}</span><strong>${esc(value)}</strong></div>`).join('')+detailBlock(serversError||resourceFailure)+`<button type="button" class="btn" onclick="showHubPanel('alerts')">Notifications (${items.length})</button>`;
  if(!panel.open)panel.showModal();
}
function latency(){
  if(statsError||!statsData?.today||!statsData.auditEnabled)return 'Not available';
  const measured=statsByServer(statsDays(14)).filter(row=>row.measured>0);
  const calls=measured.reduce((sum,row)=>sum+row.measured,0);
  return calls?Math.round(measured.reduce((sum,row)=>sum+row.durationMs,0)/calls)+' ms':'Not available';
}
function paintOverview(){
  const box=document.getElementById('overview-data');
  if(!box)return;
  if(!serversLoaded){box.innerHTML='<ul>'+skeleton(3)+'</ul>';return}
  if(serversError){overviewMarkup='';box.innerHTML=problemPanel('Dashboard unavailable',safeDetail(serversError));return}
  const summary={count:servers.length,tools:totalTools,enabled:servers.filter(s=>!s.disabled).length,memory:resourceSnapshot?.daemon?.memoryMb==null?null:Math.round(resourceSnapshot.daemon.memoryMb)+' MB'};
  for(const state of ['running','indexed','asleep','disabled','failed','pending'])summary[state]=servers.filter(s=>serverState(s)===state).length;
  if(agentSummary&&!agentSummary.manifest_error){
    const tools=agentTools(agentSummary);
    summary.wired=tools.filter(t=>t.wired).length;
    summary.found=tools.filter(t=>!t.wired&&t.detected).length;
  }
  const days=!statsError&&statsData?.today&&statsData.auditEnabled?statsDays(14).map(day=>({day,calls:statsDay(day).calls})):[];
  const body=overviewContent(summary,days,openItems().slice(0,4).map(entry=>incidentRow(entry,false)).join(''));
  const detail=`<div class="health-strip"><span>Last successful sync <b>${esc(stamp(liveSync?.last_success))}</b></span><span>Average measured call (14 days) <b>${esc(latency())}</b></span></div>`;
  if(body+detail!==overviewMarkup){overviewMarkup=body+detail;box.innerHTML=overviewMarkup}
}
async function refreshOverview(){
  if(connecting||sessionRefused)return;
  connecting=true;
  if(!serversLoaded)paintOverview();
  const button=document.getElementById('refresh-hub');button.disabled=true;
  const jobs=[fetchServers(),fetchStats(),fetchGuardrails(),fetchTokenAlerts(),folderBrowser.inventory(),
    api('GET','/api/agents/status?summary=1').then(status=>{agentSummary=status;sourceState('Agent status',true);syncIssues(status)}).catch(error=>{sourceState('Agent status',false,error.message)}),
    api('GET','/api/resources').then(snapshot=>{resourceSnapshot=snapshot;resourceFailure='';sourceState('Resources',true)}).catch(error=>{resourceSnapshot=null;resourceFailure=error.message;sourceState('Resources',false,error.message)})];
  try{await Promise.allSettled(jobs)}finally{connecting=false;button.disabled=false;folderBrowser.counts();paintHealth()}
}

function overviewContent(project,days,incidents){
  const cards=[['servers','Servers',project.count,project.enabled+' enabled'],['tools','Tools',project.tools,'Indexed'],['subagents','Connected agents',project.wired,project.found==null?'Not checked':project.found+' more detected'],['stats','Memory',project.memory,'Daemon']];
  const metrics=cards.map(([icon,label,num,detail])=>`<div class="hub-metric"><dt>${hubIcons[icon]}${label}</dt><dd>${esc(num??'N/A')}<small class="hub-note">${esc(detail)}</small></dd></div>`).join('');
  const total=days.reduce((sum,row)=>sum+row.calls,0),peak=Math.max(1,...days.map(row=>row.calls));
  const graph=days.length?`<b class="chart-total">${count(total)}</b> <span class="hub-note">${total===1?'call':'calls'} in ${plural(days.length,'day')}</span><ul class="spark" aria-label="Daily calls">${days.map(row=>`<li aria-label="${esc(row.day)}, ${plural(row.calls,'call')}" title="${esc(row.day)} · ${plural(row.calls,'call')}" style="height:${row.calls/peak*100}%"></li>`).join('')}</ul><div class="chart-label"><span>${esc(days[0].day)}</span><span>${esc(days.at(-1).day)}</span></div>`:'<p class="hub-note">Activity unavailable</p>';
  const breakdown=[['Running',project.running,'ok'],['Indexed, not checked',project.indexed,''],['Asleep',project.asleep,''],['Disabled',project.disabled,''],['Errors',project.failed,'bad'],['Pending',project.pending,'']].filter(([key,value])=>key!=='Pending'||value);
  return `<dl class="hub-metrics">${metrics}</dl>
  <div class="hub-grid"><section class="hub-card"><div class="line-pair"><h2>Server health</h2><button class="link" onclick="switchView('servers')">All servers →</button></div>${breakdown.map(([title,num,tone])=>`<div class="line-pair"><span><i class="status-dot ${tone}"></i>${title}</span><strong>${num??'N/A'}</strong></div>`).join('')}</section>
  <section class="hub-card"><div class="line-pair"><h2>Activity</h2><button class="link" onclick="switchView('stats')">Statistics →</button></div>${graph}</section></div>
  <section class="hub-card events"><div class="line-pair"><h2>${incidents?'Needs attention':'No open notifications'}</h2><button class="link" onclick="showHubPanel('alerts')">All notifications →</button></div>${incidents}</section>`;
}

function agentDisplayName(t){return {copilot:'GitHub Copilot',windsurf:'Windsurf'}[t.id]||t.name}
function agentToolRow(t){
  const name=esc(agentDisplayName(t));
  const state=agentStatus?.sync_health?.agents?.[t.id];
  const issues=toolAttention(t)+(state?.skipped||0)+Number(state?.state==='error');
  const label=t.wired?'Connected':t.detected?'Detected':'Available';
  const delivery={synced:'Synchronized',error:'Sync failed',conflict:'Conflict'}[state?.state]||'Not recorded';
  const button=toolPending===t.id?'':`<button type="button" class="btn${t.wired?' btn-danger':''}" ${toolBusy?'disabled':''} onclick="${t.wired?'toolDisconnectAsk':'toolConnect'}(this)">${toolBusy===t.id?'Working…':t.wired?'Disconnect':'Connect'}</button>`;
  return `<li class="agent-item" data-tool="${esc(t.id)}" data-name="${name}">
    ${mark(agentDisplayName(t))}
    <div><b translate="no">${name}</b><p class="hub-note">${label}${t.wired?` · ${issues?plural(issues,'issue'):'No reported issues'}`:''}</p></div>
    ${t.wired?`<div><span class="${issues?'is-bad':''}">${delivery}</span><p class="hub-note">Last success · ${esc(stamp(state?.last_success))}</p></div>
      <button type="button" class="btn" aria-label="Details for ${name}" onclick="agentDetails(this)">Details</button>
      <details class="agent-actions"><summary aria-label="Actions for ${name}">•••</summary><div>${button}<button type="button" class="btn" onclick="settingsOpenAt('agent-binaries')">Executables</button></div></details>`:`<div class="agent-connect">${button}</div>`}
    </li>`;
}
function agentDetails(el){
  const row=toolOf(el),agent=agentTools(agentStatus).find(t=>t.id===row.id);
  if(!agent)return;
  document.getElementById('hub-panel-title').textContent=row.name;
  const contents=toolContents(agent);
  const conflicts=agentStatus.sync_health?.agents?.[agent.id]?.conflicts||[];
  document.getElementById('hub-panel-body').innerHTML=`<p class="hub-note">What McpHub wrote for this agent. Only the agent can confirm what it loaded.</p>
    ${contents.length?`<dl class="delivery" translate="no">${contents.map(receiveRow).join('')}</dl>`:'<p>No delivery details recorded.</p>'}
    ${agentStatus.session_note?`<p>${esc(agentStatus.session_note)}</p>`:''}
    ${conflicts.length?`<details><summary>Naming conflicts (${count(conflicts.length)})</summary><ul>${conflicts.map(entry=>`<li translate="no">${esc(entry)}</li>`).join('')}</ul></details>`:''}`;
  document.getElementById('hub-panel').showModal();
}
function agentGroup(title,tools,fold=false){
  if(!tools.length)return '';
  const countTitle=`${title} <span class="hub-note">${count(tools.length)}</span>`;
  const rows=`<ul class="agent-list">${tools.map(agentToolRow).join('')}</ul>`;
  return fold?`<details class="agent-group"${toolsOpen?' open':''} ontoggle="toolsOpen=this.open"><summary>${countTitle}</summary><p>Connecting writes your rules and skills to the agent’s supported locations, even if it is not installed yet.</p>${rows}</details>`:`<section class="agent-group"><h3>${countTitle}</h3>${rows}</section>`;
}
function describeAlerts(){
  const health=agentStatus?.sync_health;
  if(!health)return '';
  return health.skipped?`<details class="technical"><summary>${plural(health.skipped,'skipped item')} · Skipped items were preserved</summary><p>Compare the personal skill with its counterpart in the agents folder. McpHub will not replace an existing folder.</p><ul>${(health.conflicts||[]).map(name=>`<li translate="no">${esc(name)}</li>`).join('')}</ul></details>`:'';
}
async function loadBinaries(){
  const box=document.getElementById('binary-list');
  try{const response=await agentsCall('/api/agents/executables');renderBinaries(response.agents)}
  catch(error){box.innerHTML=problemPanel('Executable detection unavailable',safeDetail(error.message))}
}
function renderBinaries(agents){
  const box=document.getElementById('binary-list');
  box.innerHTML=agents.map(binaryRow).join('');
}
function binaryRow(row,index){
  return `<div data-cli="${esc(row.id)}" class="binary-item">
    <div class="line-pair"><div><b translate="no">${esc(row.name)}</b> <span class="hub-note">${esc(row.state)}${row.source?' · '+esc(row.source):''}</span></div>
    <button class="btn" type="button" onclick="binaryAction(this,'test')" aria-label="Test ${esc(row.name)}">Test</button></div>
    <div class="mono" translate="no">${esc(row.path||row.reason||'No executable detected')}${row.resolved&&row.resolved!==row.path?'<br>→ '+esc(row.resolved):''}</div>
    <output role="status" aria-live="polite"></output>
    ${row.locked?'<p class="hub-note">Controlled by the daemon environment.</p>':`<details><summary>Configure path</summary><label for="bin-${index}">Absolute executable path</label>
      <div class="bin-controls"><input class="inp mono" translate="no" spellcheck="false" autocomplete="off" type="text" id="bin-${index}" value="${esc(row.manual||'')}">
      <button class="btn btn-primary" type="button" onclick="binaryAction(this,'save')">Save</button>
      <button class="btn" type="button" onclick="binaryAction(this,'auto')">Use automatic detection</button></div></details>`}
    </div>`;
}
async function binaryAction(button,action){
  const row=button.closest('[data-cli]'),id=row.dataset.cli,output=row.querySelector('output');
  const test=action==='test',path=action==='save'?row.querySelector('input').value.trim():'';
  if(action==='save'&&!path){output.textContent='Enter a path or choose automatic detection.';return}
  button.disabled=true;output.textContent=test?'Checking…':'Saving…';
  try{
    const reply=await agentsSend(test?'POST':'PUT','/api/agents/executables'+(test?'/test':''),test?{id}:{id,path});
    if(test){output.textContent=`Version ${reply.version} · ${reply.resolved}`;output.translate=false}
    else{
      const saved=reply.agents.find(agent=>agent.id===id);
      if(!saved)throw new Error('Missing executable status.');
      if(row.isConnected){
        const index=Array.from(row.parentElement.children).indexOf(row);
        const focus=row.contains(document.activeElement)||document.activeElement===document.body;
        row.outerHTML=binaryRow(saved,index);
        if(focus)document.querySelector(`[data-cli="${CSS.escape(id)}"] button`)?.focus();
      }
      notify('Executable preference saved.');
    }
  }catch(error){output.textContent=safeDetail(error.message)}
  finally{button.disabled=false}
}
function reportTokens(){
  const items=tokenAlerts.map((alert,index)=>({
    id:JSON.stringify([alert.service,alert.tenant,alert.var,alert.name]),
    name:alert.name||alert.var||'Credential',
    title:alert.level==='soon'?'Credential expires soon.':'Credential requires renewal.',
    label:alert.service==='oauth'?'Reconnect':'Renew',action:'renew',index,
    level:alert.level==='soon'?'warn':'bad',critical:alert.level!=='soon',
    detail:alert.message||alert.detail||alert.level
  }));
  updateSource('credentials',items);
}

// Close secondary actions without stealing focus from another control.
document.addEventListener('click',event=>{
  for(const menu of document.querySelectorAll('.agent-actions[open]')){
    if(!menu.contains(event.target)||event.target.closest('button'))menu.open=false;
  }
});
document.addEventListener('keydown',event=>{
  if(event.key!=='Escape')return;
  const menu=document.activeElement?.closest('.agent-actions[open]');
  if(menu){menu.open=false;menu.querySelector('summary').focus()}
});


if(MCPHUB_SESSION){
  bindShell();
  checkWelcome();
  libControls();
  if(currentView!=='overview')refreshOverview();

  catalogFromHash();
  setInterval(()=>{if(!sessionRefused)fetchTokenAlerts()},300000);
  setInterval(()=>{if(!sessionRefused)fetchGuardrails()},60000);
}
