const folderBrowser = (() => {

const symbol=(paths,size=18)=>`<svg width="${size}" height="${size}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${paths}</svg>`;
const glyphs={
 search:symbol('<circle cx="10.5" cy="10.5" r="6.75"/><path d="m16 16 5 5"/>'),
 grid:symbol('<rect x="3.5" y="3.5" width="6.5" height="6.5" rx="1.4"/><rect x="14" y="3.5" width="6.5" height="6.5" rx="1.4"/><rect x="3.5" y="14" width="6.5" height="6.5" rx="1.4"/><rect x="14" y="14" width="6.5" height="6.5" rx="1.4"/>'),
 list:symbol('<path d="M8.5 5.5h12m-12 6.5h12m-12 6.5h12M3.3 5.5h.9M3.3 12h.9m-.9 6.5h.9"/>'),
 previous:symbol('<path d="m15 5-7 7 7 7"/>'),next:symbol('<path d="m9 5 7 7-7 7"/>'),
 sort:symbol('<path d="M8 5h12M8 10h8m-8 5h5m-9-10v15m-2.5-3 2.5 3 2.5-3"/>'),
 down:symbol('<path d="m6 9 6 6 6-6"/>',14),
 up:symbol('<path d="M12 20V4m-7 7 7-7 7 7"/>',16),
 parent:symbol('<path d="M3 7V5a1 1 0 0 1 1-1h5l2 2h9a1 1 0 0 1 1 1v11.2A1.8 1.8 0 0 1 19.2 20H4.8A1.8 1.8 0 0 1 3 18.2ZM3 9h18"/>')
};
const emblems=[
 '<path d="m3.3 20.7 2.8-12 8.1-2.9 4 4-2.9 8.1-12 2.8Zm0 0 6.4-6.4m4-8.5 3-3a1.4 1.4 0 0 1 2 0l2.5 2.5a1.4 1.4 0 0 1 0 2l-3 3"/><circle cx="11.25" cy="12.75" r="2.15"/>',
 '<path d="m7 6-5.5 6L7 18m10-12 5.5 6-5.5 6m-3-15-4 18"/>',
 '<ellipse cx="12" cy="5.6" rx="8.2" ry="3.4"/><path d="M3.8 5.6v12.8c0 4.5 16.4 4.5 16.4 0V5.6M3.8 12c0 4.5 16.4 4.5 16.4 0"/>',
 '<path d="m7.5 15 11 4V3.5l-11 4H4.8a2 2 0 0 0-2 2V13a2 2 0 0 0 2 2h2.7V7.5M5 15l1.5 6h3l-1.6-5.8m13.3-6.4a6 6 0 0 1 0 5"/>',
 '<rect x="2.7" y="2.7" width="7.5" height="7.5" rx="2.1"/><rect x="13.8" y="13.8" width="7.5" height="7.5" rx="2.1"/><path d="M14 6.5h1.5a2 2 0 0 1 2 2V10M10 17.5H8.5a2 2 0 0 1-2-2V14"/>',
 '<path d="M12 2c2.4 2.1 5.1 3.2 8 3.7v6.2c0 4.8-4 8.2-8 10.1-4-1.9-8-5.3-8-10.1V5.7C6.9 5.2 9.6 4.1 12 2Z"/><path d="m8.7 12.2 2.3 2.3 4.7-5"/>',
 '<path d="M10 3c1.4 7 2.5 8.2 9 9.5-6.5 1.3-7.6 2.5-9 9.5-1.4-7-2.5-8.2-9-9.5C7.5 11.2 8.6 10 10 3ZM19 1.5V8m-3.25-3.25h6.5M20 17v4.5M17.75 19.25h4.5"/>'
];
const folderArt=index=>`<svg class="folder-art" aria-hidden="true" viewBox="0 0 136 110" fill="none">
 <use href="#directory-base"/>
 <g transform="translate(49 43) scale(1.58)" stroke-linecap="round" stroke-linejoin="round" stroke-width="1.78">
  <g stroke="#d4f7ff" opacity=".53" transform="translate(0 .72)">${emblems[index]||""}</g>
  <g stroke="#0669aa" opacity=".72">${emblems[index]||""}</g>
 </g></svg>`;
const folderDefs=`<svg width="0" height="0" class="finder-defs" aria-hidden="true"><defs>
 <linearGradient id="folder-gradient" x1="0" y1="0" x2="0.05" y2="1"><stop stop-color="#6fd1fa"/><stop offset=".56" stop-color="#158bd4"/><stop offset="1" stop-color="#0d83d0"/></linearGradient>
 <linearGradient id="folder-face" x1="0" x2="0.07" y1="0" y2="1"><stop stop-color="#99e3ff"/><stop offset=".065" stop-color="#7dd9ff"/><stop offset=".52" stop-color="#59c2f8"/><stop offset="1" stop-color="#31a8ed"/></linearGradient>
 <linearGradient id="folder-edge" x1="0" y1="0" x2="0" y2="1"><stop stop-color="#c7f5ff"/><stop offset="1" stop-color="#178bd4"/></linearGradient>
 <linearGradient id="sheet" x1="0" y1="0" x2="0" y2="1"><stop stop-color="#fff"/><stop offset=".16" stop-color="#bbdae8"/></linearGradient>
 <g id="directory-base">
 <path d="M8 95V15Q8 6.5 17 6.5H48Q52 6.5 55.8 10L63 16Q65.6 18 70 18H119Q128 18 128 27V95Q128 103 119 103H17Q8 103 8 95Z" fill="url(#folder-gradient)" stroke="#299ade" stroke-width=".75"/>
 <path d="M10 24V15Q10 8 17 8H47Q52 8 54.5 11L62 17.5Q65 20 69 20H119Q126 20 126 27" stroke="#adf0ff" stroke-width="1.3"/>
 <rect x="13" y="23.5" width="110" height="62" rx="5.5" fill="#cae4ed"/>
 <rect x="11" y="25.3" width="114" height="63" rx="6" fill="url(#sheet)"/>
 <path d="M6.5 37Q6 28.6 15.5 28.6H120.5Q130 28.6 129.5 37L127.2 95Q127 103 118.4 103H17.6Q9 103 8.8 95Z" fill="url(#folder-face)" stroke="url(#folder-edge)" stroke-width="1.25"/>
 <path d="M7.6 38Q7 30 16 30H120Q129 30 128.4 38" stroke="#e1faff" stroke-width="1.1" opacity=".9"/>
 <path d="M10.2 94Q10.4 101.5 18 101.5H118Q125.6 101.5 125.8 94" stroke="#a9eaff" stroke-width=".85" opacity=".6"/></g>
 </defs></svg>`;


  const local = labelForLocale;
  const byId = id => document.getElementById(id);
  const section = byId('view-folders');
  const kinds = ['server','skill','rule','plugin','guardrail'];
  const manager = {server:'servers',skill:'skills',rule:'rules',plugin:'plugins',guardrail:'settings'};
  const labels = catalogueLabels;
  const viewIcon = view => document.querySelector('[data-view="'+view+'"] svg').outerHTML;
  const icon = type => type==='guardrail' ? symbol(emblems[5]) : viewIcon(manager[type]);
  const titleOf = entry => entry.label || entry.name;
  const folderName = id => displayGroup(groups.find(group=>group.id===id)||ungrouped);
  const countText = total => total===1 ? local('1 élément','1 item') : count(total)+local(' éléments',' items');
  const modes = {folders:'grid',items:'list'};
  const orders = {folders:'theme',items:'name'};
  const pageSize = 12;
  let kind='server', folder=null, query='', scope='here', page=0, items=[];
  let loading, generation=0, ready=false, movingInside=false, libraryKind='server';
  const path = () => 'folders/'+kind+(folder===null?'':'/'+encodeURIComponent(folder));
  const title = () => labels[kind]+(folder===null?'':' / '+folderName(folder));
  const allFolders = () => folder===null&&!query.trim();
  const modeKey = () => allFolders()?'folders':'items';
  function go(type, id=null, restoring=false) {
    kind=type;
    folder=id;
    query='';
    scope='here';
    page=0;
    movingInside=currentView==='folders';
    switchView('folders',restoring);
    movingInside=false;
  }
  function restore(requested) {
    const [,type,id]=requested.split('/');
    if(!kinds.includes(type))return switchView('overview',true);
    let restored=null;
    try{if(id!==undefined)restored=decodeURIComponent(id)}
    catch{return switchView('overview',true)}
    go(type,restored,true);
  }
  function previous() {
    if(folder!==null){
      const last=folder;
      go(kind);
      [...section.querySelectorAll('[data-folder]')].find(button=>button.dataset.folder===last)?.focus();
    }else switchView('overview');
  }
  function backButton(view) {
    const back=byId('return-home');
    back.hidden=view==='overview'||view==='folders';
    const parent=kinds.find(type=>manager[type]===view&&view!=='settings');
    const target=parent?labels[parent]:local('Tableau de bord','Dashboard');
    back.title=parent?local('Retour vers ','Back to ')+target:local('Retour au tableau de bord','Back to dashboard');
    back.setAttribute('aria-label',back.title);
    back.onclick=()=>parent?go(parent):switchView('overview');
  }
  function init() {
    document.documentElement.lang=local('fr','en');
    byId('rail').setAttribute('aria-label',local('Espace de travail','Workspace'));
    byId('toggle-rail').setAttribute('aria-label',local('Afficher ou masquer la navigation','Toggle navigation'));
    byId('hub-panel').querySelector('.icon-btn').setAttribute('aria-label',local('Fermer','Close'));
    document.querySelector('.stats-tabs').setAttribute('aria-label',local('Statistiques','Statistics'));
    document.querySelector('.skip').textContent=local('Aller au contenu','Skip to content');
    const rail=document.querySelector('#rail .nav');
    const advanced=byId('advanced-views');
    advanced.setAttribute('aria-label',local('Gestion avancée','Advanced management'));
    const controls=Object.fromEntries([...rail.querySelectorAll('[data-view]')].map(button=>[button.dataset.view,button]));
    const group=(heading,buttons)=>{
      const block=document.createElement('section');
      block.setAttribute('aria-label',heading);
      const caption=document.createElement('h2');
      caption.textContent=heading;
      block.append(caption,...buttons);
      return block;
    };
    const shortcuts=kinds.map(type=>{
      const button=document.createElement('button');
      button.type='button';
      button.dataset.view='folders';
      button.dataset.kind=type;
      button.title=labels[type];
      button.setAttribute('aria-label',labels[type]);
      button.innerHTML=`${icon(type)}<span>${labels[type]}</span><span class="rail-total"></span>`;
      button.onclick=()=>go(type);
      return button;
    });
    for(const [view,button] of Object.entries(controls)){
      if(['overview','library','stats','catalogue'].includes(view))continue;
      button.classList.add('btn');
      advanced.append(button);
    }
    const catalogue=group(local('Catalogue','Catalog'),shortcuts);
    const heading=catalogue.querySelector('h2');
    controls.catalogue.className='catalog-link';
    controls.catalogue.title=local('Gérer le catalogue','Manage catalog');
    controls.catalogue.setAttribute('aria-label',controls.catalogue.title);
    heading.replaceChildren(controls.catalogue);
    rail.replaceChildren(group(local('Accueil','Home'),[controls.overview]),catalogue,
      group(local('Découvrir','Discover'),[controls.library]),group(local('Suivi','Monitoring'),[controls.stats]));
    document.body.insertAdjacentHTML('beforeend',folderDefs);
    byId('return-home').innerHTML=glyphs.previous;
    for(const view of ['overview','stats','library'])byId('view-'+view).querySelector('h1').textContent=controls[view].title;
    for(const [key,caption] of Object.entries({usage:'Utilisation',measures:'Mesures',failures:'Erreurs',savings:'Économies',resources:'Ressources',studies:'Études'})){
      if(frenchUI)byId('stats-tab-'+key).textContent=caption;
    }
    byId('stats-journal').textContent=local('Journal des événements','Event log');
    document.addEventListener('keydown',keyboard);
  }
  function inventory() {
    if(!loading){
      loading=agentsCall('/api/catalogue').then(response=>{
        if(!Array.isArray(response.items))throw Error(local('Catalogue invalide','Invalid catalog'));
        catalogItems=response.items;
        ready=true;
      }).catch(error=>{ready=false;throw error}).finally(()=>{loading=null});
    }
    return loading;
  }
  function entries() {
    const protections=(guardrails?.servers||[]).flatMap(server=>[...server.routes,...server.brought].map(rule=>({
      name:rule.id,label:server.server+' · '+rule.tool,description:rule.why||rule.blocks,
      kind:'guardrail',suggestion:'security',effective:rule.effective??(server.applies?rule.mode:'unapplied')
    })));
    return [...servers.map(server=>({...server,kind:'server'})),...catalogItems.map(entry=>entry.protected?{...entry,kind:'guardrail'}:entry),...protections];
  }
  function counts() {
    const totals=new Map(kinds.map(type=>[type,0]));
    for(const entry of entries())totals.set(entry.kind,totals.get(entry.kind)+1);
    for(const button of document.querySelectorAll('#rail [data-kind]')){
      const type=button.dataset.kind;
      const available=type==='server'?serversLoaded&&!serversError:ready&&(type!=='guardrail'||guardrails&&!guardrailsError);
      const badge=button.querySelector('.rail-total');
      badge.textContent=available?count(totals.get(type)):'';
      button.setAttribute('aria-label',labels[type]+(available?', '+countText(totals.get(type)):''));
    }
  }
  async function open() {
    const stamp=++generation;
    section.innerHTML=`<div class="hub-heading"><div class="finder-title">
      <button type="button" class="parent-folder" id="folder-back">${glyphs.previous}</button><h1 tabindex="-1"></h1></div>
      <div class="open-lib"><button class="btn" type="button" id="folder-manage">${local('Gérer','Manage')}</button>
      ${['server','skill'].includes(kind)?`<button class="btn btn-primary" type="button" id="folder-library">${viewIcon('library')}${local('Bibliothèque','Library')}</button>`:''}</div></div>
      <div class="finder-toolbar"><div id="arrange"></div><label class="finder-search">${glyphs.search}<input type="search" id="folder-query" autocomplete="off" spellcheck="false"><kbd>⌘ K</kbd></label></div>
      <div id="folder-scopes"></div><div id="folder-content"></div><div class="folder-foot" id="folder-foot"></div>`;
    byId('folder-back').onclick=previous;
    byId('folder-manage').onclick=()=>kind==='guardrail'?settingsOpenAt('settings-guardrails'):switchView(manager[kind]);
    if(byId('folder-library'))byId('folder-library').onclick=()=>{libraryKind=kind;switchView('library')};
    const field=byId('folder-query');
    field.oninput=()=>{query=field.value;page=0;if(!query.trim())scope='here';render()};
    const canDisplay=ready&&serversLoaded&&!serversError&&guardrails&&!guardrailsError;
    field.disabled=!canDisplay;
    if(canDisplay)render();
    else {
      heading();
      byId('folder-content').innerHTML='<ul class="rows">'+skeleton(3)+'</ul>';
    }
    section.querySelector('h1').focus({preventScroll:true});
    if(canDisplay&&movingInside)return;
    try{
      await Promise.all([inventory(),fetchServers(),fetchGuardrails()]);
      if(stamp!==generation||currentView!=='folders')return;
      if(serversError||guardrailsError)throw Error(serversError||guardrailsError);
      if(folder!==null&&folder!==''&&!groups.some(group=>group.id===folder))folder=null;
      field.disabled=false;
      counts();
      render();
    }catch(error){
      if(stamp!==generation||currentView!=='folders')return;
      field.disabled=true;
      byId('folder-content').innerHTML=problemPanel(local('Catalogue indisponible','Catalog unavailable'),local('Impossible de charger le catalogue. Réessaie dans un instant.',error.message))+
        `<button id="folder-retry" type="button" class="btn">${local('Réessayer','Retry')}</button>`;
      byId('folder-retry').onclick=open;
    }
  }
  function heading() {
    const caption=folder===null?labels[kind]:folderName(folder);
    section.querySelector('h1').textContent=caption;
    byId('crumb').textContent=title();
    document.title=title()+' · McpHub';
    const back=byId('folder-back');
    back.title=folder!==null?
      local('Retour aux dossiers','Back to folders'):local('Retour au tableau de bord','Back to dashboard');
    back.setAttribute('aria-label',back.title);
    const field=byId('folder-query');
    field.placeholder=local('Rechercher dans ','Search in ')+caption;
    field.setAttribute('aria-label',field.placeholder);
  }
  function options(values,selected) {
    return values.map(([key,label])=>`<option value="${esc(key)}"${key===selected?' selected':''}>${esc(label)}</option>`).join('');
  }
  function toolbar() {
    const key=modeKey();
    const choices=allFolders()?[['theme',local('Ordre des thèmes','Theme order')],['name',local('Nom','Name')],['total',local('Nombre','Count')]]:
      [['name',local('Nom','Name')],['state',local('État','Status')]];
    const mode=(value,label)=>`<button type="button" title="${label}" aria-label="${label}" data-mode="${value}" aria-pressed="${modes[key]===value}">${glyphs[value]}</button>`;
    const arrangement=byId('arrange');
    arrangement.innerHTML=`<div class="finder-modes" role="group" aria-label="${local('Présentation','View')}">${mode('grid',local('Grille','Grid'))}${mode('list',local('Liste','List'))}</div>
      <label class="order-files">${glyphs.sort}<span>${choices.find(([id])=>id===orders[key])[1]}</span>${glyphs.down}<select aria-label="${local('Trier par','Sort by')}">${options(choices,orders[key])}</select></label>`;
    for(const button of arrangement.querySelectorAll('button'))button.onclick=()=>{
      modes[key]=button.dataset.mode;
      render();
      arrangement.querySelector('[aria-pressed=true]').focus();
    };
    arrangement.querySelector('select').onchange=event=>{orders[key]=event.target.value;page=0;render();arrangement.querySelector('select').focus()};
    const scopes=byId('folder-scopes');
    const filters=[['here',folder===null?labels[kind]:folderName(folder)]];
    if(folder!==null)filters.push(['section',labels[kind]]);
    filters.push(['all',local('Tout le catalogue','Entire catalog')]);
    scopes.innerHTML=query.trim()?`<div class="find-scopes" role="group" aria-label="${local('Rechercher dans','Search in')}">${filters.map(([id,label])=>
      `<button class="btn" data-scope="${id}" type="button" aria-pressed="${scope===id}">${esc(label)}</button>`).join('')}</div>`:'';
    for(const button of scopes.querySelectorAll('button'))button.onclick=()=>{
      scope=button.dataset.scope;page=0;render();scopes.querySelector('[aria-pressed=true]').focus();
    };
  }


  function state(entry) {
    if(entry.protected)return local('Protégé','Protected');
    if(entry.kind==='guardrail')return ({auto:local('Auto','Auto'),ask:local('Demander','Ask'),off:local('Désactivé','Disabled'),unapplied:local('Non appliqué','Not applied')})[entry.effective]||'';
    const active=entry.kind==='server'?!entry.disabled:entry.kind==='plugin'&&entry.routed?
      settings.pluginSwitches?.[entry.name]?.['*']?.['*']??true:null;
    return active===null?'':active?local('Actif','Active'):local('Inactif','Inactive');
  }
  function summary(entry) {
    if(entry.kind==='server')return entry.tools===1?local('1 outil','1 tool'):count(entry.tools||0)+local(' outils',' tools');
    return entry.description||'';
  }
  function directories(pool) {
    const totals=new Map(groups.map(group=>[group.id,0]));
    for(const entry of pool)totals.set(entry.group,(totals.get(entry.group)||0)+1);
    const ordered=[...totals];
    if(orders.folders==='name')ordered.sort(([left],[right])=>folderName(left).localeCompare(folderName(right)));
    if(orders.folders==='total')ordered.sort((left,right)=>right[1]-left[1]);
    return `<div class="folder-collection mode-${modes.folders}" role="group" aria-label="${local('Dossiers','Folders')}">${ordered.map(([id,total])=>
      `<button class="directory entry-target" type="button" data-folder="${esc(id)}">${folderArt(Object.keys(themeLabels).indexOf(id))}
        <span class="folder-title">${esc(folderName(id))}</span><span class="folder-count">${countText(total)}</span>${modes.folders==='list'?glyphs.next:''}</button>`).join('')}</div>`;
  }
  function fileTile(entry,index) {
    const location=query.trim()?`<span class="file-path">${labels[entry.kind]} / ${esc(folderName(entry.group))}</span>`:'';
    return `<button type="button" class="file-tile entry-target" data-entry="${index}" aria-haspopup="dialog">
      <span class="file-art">${icon(entry.kind)}</span><span class="file-content"><strong>${esc(titleOf(entry))}</strong>${location}
      <span class="file-summary">${esc(summary(entry))}</span></span><span class="file-state">${state(entry)}</span>${modes.items==='list'?glyphs.next:''}</button>`;
  }
  function files(pool) {
    if(!pool.length)return `<div class="nothing-found">${query.trim()?glyphs.search:folderArt(Object.keys(themeLabels).indexOf(folder))}
      <h2>${query.trim()?local('Aucun résultat','No results'):local('Ce dossier est vide','This folder is empty')}</h2>
      <p>${query.trim()?local('Essaie un autre mot ou élargis la recherche.','Try another word or broaden the search.'):local('Tu peux déplacer un élément ici depuis sa fiche.','Move an item here from its details.')}</p></div>`;
    page=Math.min(page,Math.ceil(pool.length/pageSize)-1);
    items=pool.slice(page*pageSize,(page+1)*pageSize);
    return `<div class="file-collection mode-${modes.items}">${items.map(fileTile).join('')}</div>`+
      (pool.length>pageSize?`<div class="file-pages"><button class="btn" type="button" data-page="-1" ${page?'':'disabled'}>${local('Précédent','Previous')}</button>
      <span>${page+1} / ${Math.ceil(pool.length/pageSize)}</span><button class="btn" type="button" data-page="1" ${(page+1)*pageSize>=pool.length?'disabled':''}>${local('Suivant','Next')}</button></div>`:'');
  }
  function render() {
    if(currentView!=='folders')return;
    heading();
    toolbar();
    let pool=entries().filter(entry=>scope==='all'||entry.kind===kind);
    for(const entry of pool)entry.group=groupId(entry.kind,entry);
    if(folder!==null&&scope==='here')pool=pool.filter(entry=>entry.group===folder);
    if(!allFolders()){
      pool.sort((left,right)=>(orders.items==='state'?state(left).localeCompare(state(right)):0)||titleOf(left).localeCompare(titleOf(right)));
      pool=discovery.rank(query,pool,titleOf,entry=>[
        entry.name,entry.description,...(entry.toolNames||[]),folderName(entry.group),labels[entry.kind]
      ].join(' '));
    }
    const host=byId('folder-content');
    const focused=document.activeElement;
    const previouslyFocused=host.contains(focused)?[...host.querySelectorAll('.entry-target')].indexOf(focused):-1;
    host.innerHTML=allFolders()?directories(pool):files(pool);
    for(const button of host.querySelectorAll('[data-folder]'))button.onclick=()=>go(kind,button.dataset.folder);
    for(const button of host.querySelectorAll('[data-entry]'))button.onclick=()=>edit(items[Number(button.dataset.entry)]);
    for(const button of host.querySelectorAll('[data-page]'))button.onclick=()=>{
      page+=Number(button.dataset.page);
      render();
      host.querySelector('.entry-target')?.focus();
    };
    if(previouslyFocused>=0)host.querySelectorAll('.entry-target')[previouslyFocused]?.focus({preventScroll:true});
    const foot=byId('folder-foot');
    foot.innerHTML=`<nav class="finder-path" aria-label="${local('Emplacement','Location')}">${icon(kind)}
      ${folder===null?`<span aria-current="page">${labels[kind]}</span>`:`<button type="button" class="location">${labels[kind]}</button>${glyphs.next}<span aria-current="page">${esc(folderName(folder))}</span>`}</nav>
      <span role="status">${countText(pool.length)}</span>`;
    if(folder!==null)foot.querySelector('button').onclick=()=>go(kind);
  }
  function keyboard(event) {
    if(currentView!=='folders'||event.defaultPrevented||document.querySelector('dialog[open],.overlay:not(.hidden)')||document.body.classList.contains('rail-open'))return;
    const command=event.metaKey||event.ctrlKey;
    if(command&&event.key.toLowerCase()==='k'){
      event.preventDefault();
      byId('folder-query').select();
      return;
    }
    if(command&&event.key==='ArrowUp'){
      event.preventDefault();
      previous();
      return;
    }
    if(event.key==='Escape'&&query){
      event.preventDefault();
      query='';
      scope='here';
      page=0;
      byId('folder-query').value='';
      render();
      return;
    }
    const targets=[...section.querySelectorAll('.entry-target')];
    const index=targets.indexOf(event.target);
    if(index<0||!event.key.startsWith('Arrow'))return;
    const columns=getComputedStyle(event.target.parentElement).gridTemplateColumns.split(' ').length;
    const offset={ArrowLeft:-1,ArrowRight:1,ArrowUp:-columns,ArrowDown:columns}[event.key];
    event.preventDefault();
    targets[index+offset]?.focus();
  }
  function edit(entry) {
    const panel=byId('hub-panel'), body=byId('hub-panel-body');
    const type=entry.kind;
    const plugin=type==='plugin'&&entry.routed&&!entry.protected;
    const active=plugin?settings.pluginSwitches?.[entry.name]?.['*']?.['*']??true:!entry.disabled;
    const text=local('Réglage général','General setting');
    const states=[['on',local('Actif','Active')],['off',local('Inactif','Inactive')]];
    const general=plugin||type==='server'?`<label class="folder-setting">${text}<select id="shared-state">${options(states,active?'on':'off')}</select></label>`:'';
    const scopeNote=entry.protected?local('Ce garde-fou reste protégé, quel que soit son dossier.','This guardrail stays protected in every folder.'):
      plugin?local('Les exceptions par projet restent prioritaires. Seuls les éléments relayés sont concernés.','Project overrides still take priority. Only relayed items are affected.'):
      type==='skill'?local('La disponibilité par projet se règle dans les profils de skills.','Project availability is managed in skill profiles.'):
      type==='plugin'?local('Activation gérée par l’application.','Activation is managed by the application.'):'';
    byId('hub-panel-title').textContent=titleOf(entry);
    body.innerHTML=`<p class="hub-note">${labels[type]} · ${esc(summary(entry))}</p>
      <label class="folder-setting">${local('Dossier','Folder')}${groupMenu(type,entry)}</label>${general}
      ${scopeNote?`<p class="hub-note">${scopeNote}</p>`:''}
      ${plugin?`<details id="folder-project"><summary>${local('Ajuster pour un projet','Adjust for a project')}</summary><div></div></details>`:''}
      <p class="hub-note" role="status" id="folder-status">${local('Enregistrement automatique','Changes save automatically')}</p>
      <button class="btn" type="button" id="entry-manage">${local('Gérer','Manage')}</button>`;
    body.querySelector('#entry-manage').onclick=()=>{panel.close();if(type==='guardrail')settingsOpenAt('settings-guardrails');else switchView(manager[type])};
    const revision=serverRevision;
    const update=async (url,patch,method='PUT')=>{
      if(revision!==serverRevision){conflictBox.hidden=false;panel.close();return}
      body.querySelectorAll('button,select').forEach(control=>control.disabled=true);
      const saved=await groupSave(url,patch,method);
      if(body.contains(form)){
        panel.close();
        if(saved)notify(local('Réglage enregistré','Setting saved'));
      }
      counts();
      render();
    };
    const form=body.querySelector('[data-kind]');
    const endpoint='/api/servers/'+encodeURIComponent(entry.name);
    form.onchange=()=>type==='server'?update(endpoint,{category:form.value||null}):
      update('/api/settings',{[type+'Categories']:{[entry.name]:form.value||null}});
    const setPlugin=(project,value)=>{
      const rules={...settings.pluginSwitches?.[entry.name]};
      const overrides={...rules[project]};
      if(value==='inherit')delete overrides['*'];else overrides['*']=value==='on';
      if(Object.keys(overrides).length)rules[project]=overrides;else delete rules[project];
      return update('/api/settings',{pluginSwitches:{[entry.name]:Object.keys(rules).length?rules:null}});
    };
    if(general)byId('shared-state').onchange=event=>plugin?setPlugin('*',event.target.value):
      update(endpoint+'/toggle',{disabled:event.target.value==='off'},'POST');
    if(plugin){
      const details=byId('folder-project');
      details.ontoggle=async ()=>{
        if(!details.open)return;
        const host=details.querySelector('div');
        host.textContent=local('Chargement…','Loading…');
        try{
          const profiles=await agentsCall('/api/agents/profiles');
          const projects=new Map(profiles.projects.map(project=>[project.root,project.names?.join(', ')||project.root]));
          const policy=settings.pluginSwitches?.[entry.name]||{};
          for(const root of Object.keys(policy))if(root!=='*'&&!projects.has(root))projects.set(root,root);
          if(!projects.size){host.textContent=local('Aucun projet configuré','No configured projects');return}
          host.innerHTML=`<label class="folder-setting">${local('Projet','Project')}<select>${options([...projects],'')}</select></label>
            <label class="folder-setting">${local('État','Status')}<select></select></label>`;
          const [project,choice]=host.querySelectorAll('select');
          project.onchange=()=>{
            const value=policy[project.value]?.['*'];
            choice.innerHTML=options([['inherit',local('Hériter','Inherit')],...states],value==null?'inherit':value?'on':'off');
          };
          project.onchange();
          choice.onchange=()=>setPlugin(project.value,choice.value);
        }catch(error){host.textContent=local('Impossible de charger les projets.',error.message)}
      };
    }
    panel.showModal();
  }


  function library() {
    const isSkill=libraryKind==='skill', chooser=byId('library-sections');
    chooser.setAttribute('role','group');
    chooser.setAttribute('aria-label',local('Bibliothèque','Library'));
    chooser.innerHTML=['server','skill'].map(type=>`<button type="button" aria-pressed="${type===libraryKind}" data-library="${type}">${labels[type]}</button>`).join('');
    for(const button of chooser.children)button.onclick=()=>{
      libraryKind=button.dataset.library;
      library();
      chooser.querySelector('[aria-pressed=true]').focus();
    };
    byId('library-mcp').hidden=isSkill;
    const container=byId('library-skills');
    container.hidden=!isSkill;
    if(!isSkill){if(!libLoaded)libSearch();return}
    if(container.childElementCount)return;
    const sources=/*SKILL_CATALOG*/[];
    const skills=sources.flatMap(source=>source.skills.map(name=>({name,source})));
    const placeholder=local('Rechercher un skill ou un dépôt','Search skills or repositories');
    container.innerHTML=`<div class="toolbar"><input id="public-skill-query" class="inp" type="search" aria-label="${placeholder}" placeholder="${placeholder}">
      <select class="inp" id="public-skill-order" aria-label="${local('Trier par','Sort by')}">
      ${options([['stars',local('Étoiles GitHub','GitHub stars')],['name',local('Nom','Name')],['recent',local('Activité du dépôt','Repository activity')]],'stars')}</select></div>
      <p class="hub-note">${local('Étoiles du dépôt GitHub au 17 décembre 2026. Vérifie le contenu avant installation.','GitHub repository stars as of December 17, 2026. Review the content before installation.')}</p>
      <p id="public-skill-total" role="status"></p><ol class="rows" id="public-skills"></ol><button type="button" class="btn" id="more-skills">${local('Voir plus','Show more')}</button>`;
    const field=byId('public-skill-query'), order=byId('public-skill-order'), more=byId('more-skills');
    let limit=24;
    function list(){
      const matches=discovery.rank(field.value,skills,skill=>skill.name,skill=>skill.source.repo);
      matches.sort((left,right)=>{
        const score=order.value==='stars'?right.source.stars-left.source.stars:
          order.value==='recent'?right.source.updated.localeCompare(left.source.updated):0;
        return score||left.name.localeCompare(right.name);
      });
      const host=byId('public-skills');
      byId('public-skill-total').textContent=countText(matches.length);
      host.innerHTML=matches.slice(0,limit).map(({name,source},index)=>`<li class="catalog-row"><div>
        <strong>${esc(name)}</strong> <span class="by">★ ${count(source.stars)}</span><br>
        <a target="_blank" rel="noopener noreferrer" href="https://github.com/${esc(source.repo)}/tree/${esc(source.branch)}/${esc(source.base)}/${esc(name)}">${esc(source.repo)}</a>
        </div><button class="btn" data-index="${index}" type="button">${local('Ajouter','Add')}</button></li>`).join('');
      for(const button of host.querySelectorAll('button'))button.onclick=()=>{
        const {name,source}=matches[Number(button.dataset.index)];
        skillAddOpen(source.repo,name,source.branch,source.base+'/'+name);
      };
      more.hidden=limit>=matches.length;
    }
    field.oninput=order.onchange=()=>{limit=24;list()};
    more.onclick=()=>{limit+=24;list()};
    list();
  }
  let studyPeriod='30';
  function studies() {
    const host=byId('stats-studies');
    if(statsError){host.innerHTML=problemPanel(local('Statistiques indisponibles','Statistics unavailable'),local('Impossible de charger les mesures.',statsError));return}
    if(!statsData){host.textContent=local('Chargement…','Loading…');return}
    const days=statsDays(studyPeriod==='all'?'all':Number(studyPeriod));
    const rows=statsByServer(days).filter(row=>row.name!==STATS_RUN&&row.calls>0);
    rows.sort((left,right)=>right.errors-left.errors||right.calls-left.calls);
    const filters=[['7',local('7 jours','7 days')],['30',local('30 jours','30 days')],['all',local('Tout l’historique','All time')]];
    host.innerHTML=`<div class="line-pair"><h2>${local('Fiabilité par serveur','Reliability by server')}</h2>
      <select class="inp" aria-label="${local('Période','Period')}">${options(filters,studyPeriod)}</select></div>
      <p class="hub-note">${local('Classés par nombre d’erreurs. La durée moyenne ne tient compte que des appels chronométrés.','Sorted by error count. Average duration includes timed calls only.')}</p>
      ${rows.length?`<div class="study-table"><table><thead><tr>${[local('Serveur','Server'),local('Appels','Calls'),local('Erreurs','Errors'),local('Taux d’erreur','Error rate'),local('Durée moyenne','Average duration')].map(label=>`<th scope="col">${label}</th>`).join('')}</tr></thead>
      <tbody>${rows.map(row=>`<tr><th scope="row">${esc(row.name)}</th><td>${count(row.calls)}</td><td>${count(row.errors)}</td>
      <td>${(row.errors/row.calls).toLocaleString(undefined,{style:'percent',maximumFractionDigits:2})}</td>
      <td>${row.measured?count(Math.round(row.durationMs/row.measured))+' ms':local('Non mesurée','Not measured')}</td></tr>`).join('')}</tbody></table></div>`:`<p>${local('Aucun appel enregistré sur cette période.','No calls recorded for this period.')}</p>`}`;
    host.querySelector('select').onchange=event=>{studyPeriod=event.target.value;studies();host.querySelector('select').focus()};
  }
  return {init,open,restore,title,path,kind:()=>kind,backButton,counts,inventory,library,studies};

})();
