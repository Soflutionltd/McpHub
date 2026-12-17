// The dashboard only renders values. Pricing, period selection and admission run in Rust.
const budgetView=(()=>{
 const tr=(en,fr)=>frenchUI?fr:en;
 const box=document.getElementById('budget-panel');
 const scopeLabels={global:tr('General','Général'),connector:tr('Connector','Connecteur'),application:tr('Application','Application'),agent:tr('Agent','Agent'),project:tr('Project','Projet'),conversation:tr('Conversation','Conversation')};
 const periods={month:tr('Month','Mois'),day:tr('Day','Jour'),conversation:tr('Conversation','Conversation'),lifetime:tr('No expiry','Sans échéance')};
 const units={calls:tr('Calls','Appels'),'money:EUR':tr('Euro cents','Centimes d’euro'),'money:USD':tr('US cents','Cents américains'),credits:tr('Credits','Crédits')};
 const btn=(id,label,primary=false)=>'<button type="button" class="btn '+(primary?'btn-primary':'')+'" data-key="'+id+'">'+label+'</button>';
 const row=(heading,action)=>'<div class="budget-row"><h2>'+heading+'</h2>'+action+'</div>';
 const format=(value,unit)=>unit.startsWith('money:')?new Intl.NumberFormat(navigator.language,{style:'currency',currency:unit.slice(6)}).format(value/100):count(value)+' '+(unit==='calls'?(value===1?tr('call','appel'):tr('calls','appels')):(value===1?tr('credit','crédit'):tr('credits','crédits'))+' · '+esc(unit.slice(8)));
 const choices=(map,selected)=>Object.entries(map).map(([key,title])=>'<option value="'+esc(key)+'" '+(key===selected?'selected':'')+'>'+esc(title)+'</option>').join('');
 const input=(key,title,value='',type='text',extra='')=>'<label>'+title+'<input autocomplete="off" name="'+key+'" value="'+esc(value)+'" type="'+type+'" '+(type==='number'?'min="0" max="9007199254740991" step="1" ':'')+extra+'></label>';
 const select=(key,title,map,selected)=>'<label>'+title+'<select name="'+key+'">'+choices(map,selected)+'</select></label>';
 const textError=error=>({
 'Quote exceeds maximum':'Le devis dépasse le coût maximal.',
 'Invalid budget policy':'Vérifie les montants, les tarifs et les limites.',
 'Missing trusted budget identity':'Cette identité doit être définie au lancement de McpHub. Aucun changement enregistré.',
 'Stale budget revision':'Les limites ont changé. Actualise les budgets avant de recommencer.',
 'Budget ledger unavailable':'Registre des budgets indisponible.',
 'Budget policy write failed':'Enregistrement des limites impossible.'
 })[error.message];
 const message=error=>frenchUI?(textError(error)||'Opération impossible. Vérifie les réglages.'):error.message;
 function render(view){
   const rows=view.rules.map(({rule:r,totals:t},i)=>{
     const money=value=>format(value,r.unit);
     const title=r.scope==='global'?tr('General budget','Budget général'):esc(r.target)+' · '+scopeLabels[r.scope];
     if(!t)return '<section>'+row(title,btn(i,tr('Edit','Modifier')))+'<b>'+money(r.limit)+'</b><p>'+tr('Each conversation has its own balance.','Chaque conversation dispose de son propre solde.')+'</p></section>';
     const summary=[['confirmed',tr('Confirmed charges','Facturé et confirmé')],['estimated',tr('Estimated','Estimé')],['pending',tr('Reserved','Réservé')],['unknown',tr('Uncertain','À vérifier')]];
     const alert=t.used>=r.limit?tr('Limit reached. Requests exceeding this budget are blocked before dispatch.','Plafond atteint. Tout appel qui dépasserait cette limite est bloqué avant envoi.'):r.warning!=null&&t.used>=r.warning?tr('Warning threshold reached.','Seuil d’alerte atteint.'):'';
     return '<section>'+row(title,btn(i,tr('Edit','Modifier')))+'<div class="budget-row"><b>'+money(t.used)+tr(' of ',' sur ')+money(r.limit)+'</b><small>'+periods[r.period||'lifetime']+'</small></div><progress aria-label="'+title+'" max="'+Math.max(1,r.limit)+'" value="'+t.used+'"></progress><div class="budget-stats">'+summary.filter(([key])=>key!=='confirmed'||r.unit!=='calls').map(([key,label])=>'<div><small>'+(key==='estimated'&&r.unit==='calls'?tr('Sent','Envoyés'):label)+'</small><b>'+money(t[key])+'</b></div>').join('')+'</div>'+(alert?'<p role="status">'+alert+'</p>':'')+'</section>';
   });
   box.innerHTML=row(tr('Budgets and alerts','Budgets et alertes'),btn('reload',tr('Refresh','Actualiser'))+btn('add',tr('Add a limit','Ajouter une limite'),true))+'<p>'+tr('No default limit. Limits cover connector calls through McpHub.','Aucun plafond par défaut. Les limites couvrent les appels aux connecteurs via McpHub.')+'</p>'+rows.join('');
   box.querySelectorAll('button').forEach(button=>button.onclick=()=>button.dataset.key==='reload'?load():editor(view,view.rules[button.dataset.key]?.rule));
 }
 function editor(view,existing){
    const dialog=document.createElement('dialog'),r=existing||{scope:'global',unit:'calls',period:'month'};
    dialog.className='budget-dialog';
    const credits=r.unit.startsWith('credits:');
    dialog.innerHTML='<form><h2>'+tr('Set a limit','Définir une limite')+'</h2><p>'+tr('Every applicable limit must be met.','Chaque limite applicable doit être respectée.')+'</p><div class="budget-grid">'+select('scope',tr('Scope','Périmètre'),scopeLabels,r.scope)+input('target',tr('Exact identity','Identité exacte'),r.target)+select('unit',tr('Unit','Unité'),units,credits?'credits':r.unit)+input('provider',tr('Credit provider','Fournisseur de crédits'),credits?r.unit.slice(8):'')+input('limit',tr('Limit','Plafond'),r.limit,'number','required')+select('period',tr('Period','Période'),periods,r.period||'lifetime')+input('warning',tr('Warning threshold in units','Seuil d’alerte en unités'),r.warning??'','number')+'</div><p class="period-info"></p><section><p>'+tr('Unpriced tools in this scope are blocked. Prices use the selected unit.','Tout outil sans tarif dans ce périmètre sera bloqué. Tarifs dans l’unité choisie.')+'</p><div class="rates"></div>'+btn('rate',tr('Add a price','Ajouter un tarif'))+'</section><p role="alert"></p><footer>'+btn('cancel',tr('Cancel','Annuler'))+'<button type="submit" class="btn btn-primary">'+tr('Save','Enregistrer')+'</button></footer></form>';
    box.append(dialog);
    dialog.onclose=()=>dialog.remove();
    const form=dialog.querySelector('form'),fields=form.elements;
    const add=(server='',tool='',price={})=>{
      const group=document.createElement('fieldset');
      group.className='budget-grid';
      group.innerHTML=input('server',tr('Connector','Connecteur'),server,'text','required')+input('tool',tr('Tool','Outil'),tool,'text','required')+input('fixed',tr('Base cost','Coût fixe'),price.fixed,'number','required')+input('maximum',tr('Maximum cost','Coût maximal'),price.maximum,'number')+input('quantity',tr('Quantity field','Champ de quantité'),price.variable?.quantity)+input('rate',tr('Price per item','Prix unitaire'),price.variable?.rate,'number')+btn('remove',tr('Remove price','Retirer ce tarif'));
      group.querySelector('button').onclick=()=>group.remove();
      form.querySelector('.rates').append(group);
    };
    for(const [server,tools] of Object.entries(r.prices||{}))for(const [tool,price] of Object.entries(tools))add(server,tool,price);
    const refresh=()=>{
      for(const [key,hide] of [['provider',fields.unit.value!=='credits'],['target',fields.scope.value==='global']]){
        fields[key].parentElement.hidden=hide;fields[key].required=!hide;
      }
      const offset=r.offset_minutes||0;
      const zone='UTC'+(offset?(offset>0?'+':'-')+String(Math.floor(Math.abs(offset)/60)).padStart(2,'0')+':'+String(Math.abs(offset)%60).padStart(2,'0'):'');
      form.querySelector('.period-info').textContent=['month','day'].includes(fields.period.value)?tr('Renewal at midnight ','Renouvellement à minuit ')+zone:'';
      if(!['global','connector'].includes(fields.scope.value)||fields.period.value==='conversation'){
        form.querySelector('.period-info').textContent+=' '+tr('Missing launcher identity blocks requests.','Sans identité définie au lancement, les appels seront bloqués.');
      }
      const free=fields.unit.value==='calls';
      form.querySelector('section').hidden=free;
      if(!free&&!form.querySelector('fieldset'))add();
      form.querySelectorAll('fieldset').forEach(group=>group.disabled=free);
    };
    fields.period.onchange=fields.unit.onchange=fields.scope.onchange=refresh;
    if(existing)for(const key of ['scope','target','unit','period','provider'])fields[key].disabled=true;
    refresh();
    form.querySelector('[data-key="rate"]').onclick=()=>add();
    form.querySelector('[data-key="cancel"]').onclick=()=>dialog.close();
    form.onsubmit=async event=>{
      event.preventDefault();
      const rule={...r,scope:fields.scope.value,unit:fields.unit.value==='credits'?'credits:'+fields.provider.value.trim():fields.unit.value,limit:fields.limit.valueAsNumber,warning:fields.warning.value===''?null:fields.warning.valueAsNumber,prices:Object.create(null)};
      if(!existing)rule.period=fields.period.value;
      if(rule.scope!=='global')rule.target=fields.target.value.trim();
      const save=form.querySelector('button[type=submit]');
      try{
        if(rule.unit!=='calls')for(const group of form.querySelectorAll('fieldset')){
           const g=group.elements,server=g.server.value.trim(),tool=g.tool.value.trim();
           const tools=rule.prices[server]??=Object.create(null);
           if(tools[tool]||Boolean(g.quantity.value)!==Boolean(g.rate.value))throw new Error('Invalid budget policy');
           tools[tool]={fixed:g.fixed.valueAsNumber,maximum:g.maximum.valueAsNumber,variable:g.quantity.value?{quantity:g.quantity.value.trim(),rate:g.rate.valueAsNumber}:null};
        }
        save.disabled=true;
        const next=await api('PUT','/api/budgets',{revision:view.revision,rule});
        dialog.close();render(next);
      }catch(error){form.querySelector('[role=alert]').textContent=message(error);save.disabled=false}
    };
    dialog.showModal();
 }
 async function load(){
   try{render(await api('GET','/api/budgets'))}catch(error){box.textContent=message(error)}
 }
 return {load};
})();
