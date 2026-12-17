const discovery = (() => {
  const aliases = new Map();
  for (const line of `/*VOCABULARY*/`.trim().split('\n')) {
    const words = line.split(/\s+/);
    for (const word of words) aliases.set(word, words[0]);
  }
  const ignored = new Set('a an of and to on in for with from the by is are le la les des du de dans pour un une avec sur au aux et en par mon mes ma ce ces que qui'.split(' '));
  const fold = value => String(value ?? '').normalize('NFD').replace(/\p{M}/gu,'').toLowerCase();
  function terms(text) {
    const words = fold(String(text).replace(/(\p{Ll})(\p{Lu})/gu,'$1 $2')).split(/[^\p{L}\d]+/u)
      .filter(word => word.length>1 && !ignored.has(word)).map(word => aliases.get(word)||word);
    const normalized = words.join(' ').replace(/\b(?:screen capture|capture screen)\b/g,'screenshot')
      .replace(/\bopen ai\b/g,'openai').replace(/\bgarde fous?\b/g,'guardrail');
    return [...new Set(normalized.split(' ').filter(Boolean))];
  }
  function rank(query, items, title, body) {
    const literal = fold(query.trim());
    if (!literal) return items.slice();
    const requested = terms(query);
    const scores = [];
    for (const item of items) {
      const name = title(item), details = body(item);
      const plain = fold(name);
      const direct = plain === literal ? 100 : plain.startsWith(literal) ? 50 : plain.includes(literal) ? 25 : 0;
      const names = terms(name), words = new Set([...names,...terms(details)]);
      const matches = requested.filter(word=>words.has(word)).length;
      const named = names.length && names.every(word=>requested.includes(word));
      const phrase = fold(details).includes(literal);
      if (!direct && !phrase && !named && (!matches || matches*2<requested.length)) continue;
      const score = direct + (phrase?3:0) + (named?8:0) + (matches===requested.length?10:0)
        + matches*2 + names.filter(word=>requested.includes(word)).length*3;
      scores.push({item,score});
    }
    return scores.sort((left,right)=>right.score-left.score).map(hit=>hit.item);
  }
  return {terms,rank};
})();
