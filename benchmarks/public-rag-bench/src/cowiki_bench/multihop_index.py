"""Fair <=256-token Hybrid Graph+Slot Retrieval Engine for MultiHop-RAG.

Key design invariants:
- Every indexed chunk has strictly <=256 estimated body tokens (matching official
  `yixuantt/MultiHop-RAG` SentenceSplitter(chunk_size=256, chunk_overlap_ratio=0.1)).
- Returned `text` for evaluation contains ONLY the clean <=256-token body chunk
  (zero chunk inflation).
- Structured OKF metadata (source, published_at ISO + natural date, title, author,
  category) is indexed alongside the body in SQLite FTS5 and contextual embedding text.
- Passage-Entity Bipartite Graph + HippoRAG 2-style Personalized PageRank (PPR)
  runs in pure CPU Python stdlib in milliseconds per query.
"""

from __future__ import annotations

import json
import math
import operator
import re
import sqlite3
import threading
import time
from collections import Counter, defaultdict
from dataclasses import dataclass
from datetime import datetime
from typing import Any, Dict, List, Optional, Sequence, Set, Tuple

from .llm_client import OpenAICompatibleClient
from .metrics import estimate_tokens


SENTENCE_SPLIT_RE = re.compile(r"(?<=[.!?])\s+(?=[A-Z0-9\"'\(\[])|\n+")
WORD_RE = re.compile(r"[A-Za-z0-9]+(?:['-][A-Za-z0-9]+)?")
ENTITY_RE = re.compile(
    r"\b(?:[A-Z][a-z0-9]+(?:\s+(?:of|the|for|and|in|on|at|to|&|de|van|von)?\s*[A-Z][a-z0-9]+){0,4}|[A-Z]{2,6}(?:-[A-Z0-9]{1,5})?)\b"
)
MONTH_NAMES = (
    "January", "February", "March", "April", "May", "June",
    "July", "August", "September", "October", "November", "December",
)
MONTH_ABBR = (
    "Jan", "Feb", "Mar", "Apr", "May", "Jun",
    "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
)
MONTH_MAP = {
    **{m.lower(): i + 1 for i, m in enumerate(MONTH_NAMES)},
    **{m.lower(): i + 1 for i, m in enumerate(MONTH_ABBR)},
    "sept": 9,
}

DATE_PATTERN_1 = re.compile(
    r"\b(January|February|March|April|May|June|July|August|September|October|November|December|"
    r"Jan|Feb|Mar|Apr|Jun|Jul|Aug|Sep|Sept|Oct|Nov|Dec)\.?\s+(\d{1,2})(?:st|nd|rd|th)?,?\s+(20\d{2})\b",
    re.IGNORECASE,
)
DATE_PATTERN_2 = re.compile(
    r"\b(\d{1,2})(?:st|nd|rd|th)?\s+(January|February|March|April|May|June|July|August|September|October|November|December|"
    r"Jan|Feb|Mar|Apr|Jun|Jul|Aug|Sep|Sept|Oct|Nov|Dec)\.?,?\s+(20\d{2})\b",
    re.IGNORECASE,
)
DATE_PATTERN_ISO = re.compile(r"\b(20\d{2})-(\d{2})-(\d{2})\b")
TIME_PATTERN_HMS = re.compile(r"\b(\d{2}:\d{2}:\d{2})\b")

STOPWORDS = frozenset(
    {
        "the", "and", "for", "with", "that", "this", "from", "are", "was", "were", "have", "has",
        "had", "not", "but", "you", "your", "they", "their", "them", "his", "her", "she", "him",
        "its", "our", "out", "about", "into", "over", "after", "before", "between", "through",
        "during", "under", "again", "further", "then", "once", "here", "there", "when", "where",
        "why", "how", "all", "any", "both", "each", "few", "more", "most", "other", "some", "such",
        "only", "own", "same", "than", "too", "very", "can", "will", "just", "should", "now",
        "who", "what", "which", "whom", "whose", "does", "did", "been", "being", "also", "while",
        "article", "articles", "report", "reported", "reports", "reporting", "published", "story",
        "news", "regarding", "concerning", "between", "following", "subsequent", "prior", "based",
        "whether", "suggest", "suggests", "indicate", "indicates", "mention", "mentions", "mentioned",
        "associated", "individual", "company", "companies", "organization", "entity", "event", "events",
        "consistent", "change", "nature", "similar", "different", "compare", "compared", "comparison",
        "according", "first", "second", "third", "last", "new", "year", "years", "month", "week", "day",
        "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday",
        "january", "february", "march", "april", "may", "june", "july", "august", "september",
        "october", "november", "december",
    }
)

GENERIC_ENTITY_STOPS = frozenset(
    {
        "the", "this", "that", "these", "those", "there", "here", "when", "where", "while", "after",
        "before", "during", "since", "because", "however", "although", "though", "still", "even",
        "also", "just", "like", "more", "most", "some", "many", "much", "such", "other", "another",
        "first", "second", "third", "last", "next", "new", "one", "two", "three", "four", "five",
        "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday",
        "january", "february", "march", "april", "may", "june", "july", "august", "september",
        "october", "november", "december", "but", "and", "for", "with", "from", "into", "over",
        "according", "meanwhile", "furthermore", "additionally", "ultimately", "specifically",
        "image", "credit", "photo", "read", "more", "table", "contents", "editor", "note",
        "who", "what", "which", "does", "did", "was", "were", "are", "has", "have", "considering",
    }
)


@dataclass
class ChunkRecord:
    chunk_id: int
    doc_id: int
    chunk_idx: int
    title: str
    source: str
    author: str
    category: str
    published_iso: str
    published_natural: str
    url: str
    body: str
    body_tokens: int
    meta_text: str
    contextual_text: str


def format_date_variants(iso_str: str) -> Tuple[str, str]:
    """Return `(YYYY-MM-DD, 'October 7, 2023 Oct 7 2023 13:41:30')`."""
    if not iso_str:
        return "", ""
    m = re.match(r"(\d{4})-(\d{2})-(\d{2})(?:[T\s](\d{2}:\d{2}:\d{2}))?", iso_str.strip())
    if not m:
        return iso_str.strip()[:10], iso_str.strip()
    y, mo, d = int(m.group(1)), int(m.group(2)), int(m.group(3))
    hms = m.group(4) or ""
    try:
        dt = datetime(y, mo, d)
    except ValueError:
        return f"{y:04d}-{mo:02d}-{d:02d}", hms
    iso_day = dt.strftime("%Y-%m-%d")
    full_month = MONTH_NAMES[mo - 1]
    short_month = MONTH_ABBR[mo - 1]
    natural = f"{full_month} {d}, {y} {short_month} {d} {y}"
    if hms:
        natural = f"{natural} {hms}"
    return iso_day, natural


def chunk_document_body(
    body: str,
    max_tokens: int = 256,
    overlap_tokens: int = 32,
) -> List[str]:
    """Sentence-aware chunker guaranteeing every chunk has <= `max_tokens` estimated tokens."""
    if max_tokens < 1:
        raise ValueError("max_tokens must be positive")
    clean = re.sub(r"[ \t]+", " ", body.replace("\r\n", "\n")).strip()
    if not clean:
        return []

    raw_sents = [s.strip() for s in SENTENCE_SPLIT_RE.split(clean) if s.strip()]
    # Break any overlong sentence into word windows strictly under max_tokens
    units: List[Tuple[str, int]] = []
    for sent in raw_sents:
        toks = estimate_tokens(sent)
        if toks <= max_tokens:
            units.append((sent, toks))
        else:
            words = sent.split()
            cur: List[str] = []
            for w in words:
                cand = " ".join(cur + [w])
                if cur and estimate_tokens(cand) > max_tokens:
                    piece = " ".join(cur)
                    units.append((piece, estimate_tokens(piece)))
                    # small overlap
                    cur = cur[-12:] + [w]
                    while estimate_tokens(" ".join(cur)) > max_tokens and len(cur) > 1:
                        cur.pop(0)
                else:
                    cur.append(w)
            if cur:
                piece = " ".join(cur)
                units.append((piece, estimate_tokens(piece)))

    chunks: List[str] = []
    idx = 0
    n = len(units)
    while idx < n:
        buf: List[Tuple[str, int]] = []
        tok_sum = 0
        j = idx
        while j < n:
            u_text, u_tok = units[j]
            if buf and tok_sum + u_tok > max_tokens:
                break
            buf.append((u_text, u_tok))
            tok_sum += u_tok
            j += 1

        chunk_text = " ".join(x[0] for x in buf).strip()
        # A single whitespace-free word can exceed the limit on its own.
        # The estimator counts at most one token per character. Slice the
        # word directly so no artificial spaces appear inside it.
        if estimate_tokens(chunk_text) > max_tokens:
            chunks.extend(chunk_text[i:i + max_tokens] for i in range(0, len(chunk_text), max_tokens))
        elif chunk_text:
            chunks.append(chunk_text)

        if j >= n:
            break

        # Rewind for sentence overlap (~overlap_tokens)
        back_toks = 0
        next_idx = j
        k = j - 1
        while k > idx and back_toks + units[k][1] <= overlap_tokens:
            back_toks += units[k][1]
            next_idx = k
            k -= 1
        idx = max(idx + 1, next_idx)

    return chunks


def extract_entities(text: str) -> List[str]:
    """Deterministic lightweight entity/phrase extractor for Passage-Entity Graph."""
    if not text:
        return []
    found: List[str] = []
    seen: Set[str] = set()
    lead_strip = frozenset(
        {"the", "of", "and", "for", "in", "on", "at", "to", "did", "does", "was", "were", "is", "are", "who", "what", "which", "after", "before", "when", "where", "while", "how", "considering", "between", "following"}
    )
    for match in ENTITY_RE.finditer(text):
        span = re.sub(r"\s+", " ", match.group(0).strip())
        low = span.lower()
        parts = low.split()
        while parts and parts[0] in lead_strip:
            parts.pop(0)
        while parts and parts[-1] in ("the", "of", "and", "for", "in", "on", "at", "to"):
            parts.pop()
        if not parts:
            continue
        norm = " ".join(parts)
        if len(norm) < 2 or norm in GENERIC_ENTITY_STOPS:
            continue
        if len(parts) == 1 and (len(norm) <= 2 and not span.isupper()):
            continue
        if norm not in seen:
            seen.add(norm)
            found.append(norm)
            if len(parts) >= 2:
                for p in parts:
                    if len(p) >= 5 and p not in GENERIC_ENTITY_STOPS and p not in STOPWORDS and p not in seen:
                        seen.add(p)
                        found.append(p)
    return found


def extract_dates_from_text(text: str) -> List[str]:
    """Extract normalized `YYYY-MM-DD` dates mentioned in a query."""
    found: List[str] = []
    seen: Set[str] = set()
    for m in DATE_PATTERN_1.finditer(text):
        mo = MONTH_MAP.get(m.group(1).lower())
        d = int(m.group(2))
        y = int(m.group(3))
        if mo and 1 <= d <= 31:
            iso = f"{y:04d}-{mo:02d}-{d:02d}"
            if iso not in seen:
                seen.add(iso)
                found.append(iso)
    for m in DATE_PATTERN_2.finditer(text):
        d = int(m.group(1))
        mo = MONTH_MAP.get(m.group(2).lower())
        y = int(m.group(3))
        if mo and 1 <= d <= 31:
            iso = f"{y:04d}-{mo:02d}-{d:02d}"
            if iso not in seen:
                seen.add(iso)
                found.append(iso)
    for m in DATE_PATTERN_ISO.finditer(text):
        iso = f"{m.group(1)}-{m.group(2)}-{m.group(3)}"
        if iso not in seen:
            seen.add(iso)
            found.append(iso)
    return found


def build_fts_or_query(text: str, max_terms: int = 28) -> str:
    """Build a safe SQLite FTS5 OR query from distinctive terms."""
    tokens = WORD_RE.findall(text)
    cleaned: List[str] = []
    seen: Set[str] = set()
    for tok in tokens:
        low = tok.lower()
        if len(low) < 2 or low in STOPWORDS:
            continue
        # Remove apostrophes/hyphens for safe FTS5 tokenizing
        safe = re.sub(r"[^a-z0-9]", "", low)
        if len(safe) < 2 or safe in STOPWORDS or safe in seen:
            continue
        seen.add(safe)
        cleaned.append(f'"{safe}"')
        if len(cleaned) >= max_terms:
            break
    return " OR ".join(cleaned)


def l2_normalize(vec: Sequence[float]) -> List[float]:
    norm = math.sqrt(sum(map(operator.mul, vec, vec)))
    if norm <= 0.0:
        return list(vec)
    inv = 1.0 / norm
    return [x * inv for x in vec]


def cosine_sim(a: Sequence[float], b: Sequence[float]) -> float:
    dot = sum(map(operator.mul, a, b))
    na = sum(map(operator.mul, a, a))
    nb = sum(map(operator.mul, b, b))
    if na <= 0.0 or nb <= 0.0:
        return 0.0
    return dot / math.sqrt(na * nb)


def dot_product(a: Sequence[float], b: Sequence[float]) -> float:
    return sum(map(operator.mul, a, b))


class MultiHopHybridIndex:
    """In-memory SQLite FTS5 + Passage-Entity Graph PPR + Pluggable Dense & Rerank Index."""

    def __init__(
        self,
        corpus: Sequence[Dict[str, Any]],
        max_chunk_tokens: int = 256,
        overlap_tokens: int = 32,
    ):
        t0 = time.perf_counter()
        self.max_chunk_tokens = max_chunk_tokens
        self.overlap_tokens = overlap_tokens
        self.chunks: List[ChunkRecord] = []
        self.doc_to_chunks: Dict[int, List[int]] = defaultdict(list)
        self.known_sources: List[str] = []
        self.source_to_chunks: Dict[str, Set[int]] = defaultdict(set)
        self.date_to_chunks: Dict[str, Set[int]] = defaultdict(set)

        # Graph structures (Passage-Entity Bipartite + Intra-Article Adjacency + Corpus Term IDF)
        self.chunk_entities: List[List[Tuple[str, float]]] = []
        self.entity_to_chunks: Dict[str, List[Tuple[int, float]]] = defaultdict(list)
        self.entity_idf: Dict[str, float] = {}
        self.term_idf: Dict[str, float] = {}
        self.chunk_vectors: Optional[List[List[float]]] = None

        source_set: Set[str] = set()
        chunk_id = 0
        for doc_id, doc in enumerate(corpus):
            title = str(doc.get("title") or "").strip()
            source = str(doc.get("source") or "").strip()
            author = str(doc.get("author") or "").strip()
            category = str(doc.get("category") or "").strip()
            url = str(doc.get("url") or "").strip()
            iso_day, nat_date = format_date_variants(str(doc.get("published_at") or ""))
            if source:
                source_set.add(source)

            meta_text = f"Title: {title} | Source: {source} | Date: {iso_day} {nat_date} | Author: {author} | Category: {category}"
            pieces = chunk_document_body(
                str(doc.get("body") or ""),
                max_tokens=max_chunk_tokens,
                overlap_tokens=overlap_tokens,
            )
            for c_idx, piece in enumerate(pieces):
                toks = estimate_tokens(piece)
                contextual = f"[{source} | {iso_day} | {title}]\n{piece}"
                rec = ChunkRecord(
                    chunk_id=chunk_id,
                    doc_id=doc_id,
                    chunk_idx=c_idx,
                    title=title,
                    source=source,
                    author=author,
                    category=category,
                    published_iso=iso_day,
                    published_natural=nat_date,
                    url=url,
                    body=piece,
                    body_tokens=toks,
                    meta_text=meta_text,
                    contextual_text=contextual,
                )
                self.chunks.append(rec)
                self.doc_to_chunks[doc_id].append(chunk_id)
                if source:
                    self.source_to_chunks[source.lower()].add(chunk_id)
                if iso_day:
                    self.date_to_chunks[iso_day].add(chunk_id)
                chunk_id += 1

        # Sort known sources longest-first for unambiguous substring matching in queries
        self.known_sources = sorted(source_set, key=len, reverse=True)

        # Build SQLite FTS5 tables (raw body AND metadata-augmented)
        self._fts_lock = threading.Lock()
        self._conn = sqlite3.connect(":memory:", check_same_thread=False)
        self._conn.execute(
            "CREATE VIRTUAL TABLE chunks_raw_fts USING fts5(chunk_id UNINDEXED, body, tokenize='unicode61 remove_diacritics 2')"
        )
        self._conn.execute(
            "CREATE VIRTUAL TABLE chunks_meta_fts USING fts5(chunk_id UNINDEXED, meta, body, tokenize='unicode61 remove_diacritics 2')"
        )
        self._conn.executemany(
            "INSERT INTO chunks_raw_fts (chunk_id, body) VALUES (?, ?)",
            [(c.chunk_id, c.body) for c in self.chunks],
        )
        self._conn.executemany(
            "INSERT INTO chunks_meta_fts (chunk_id, meta, body) VALUES (?, ?, ?)",
            [(c.chunk_id, c.meta_text, c.body) for c in self.chunks],
        )
        self._conn.commit()

        # Build Passage-Entity Bipartite Graph
        self._build_entity_graph()
        self.build_ms = (time.perf_counter() - t0) * 1000.0

    def _build_entity_graph(self) -> None:
        n_chunks = len(self.chunks)
        raw_chunk_ents: List[List[str]] = []
        ent_df: Counter = Counter()

        for c in self.chunks:
            # Extract entities from body + title (NOT source name, which is too broad a hub)
            ents = extract_entities(f"{c.title}. {c.body}")
            raw_chunk_ents.append(ents)
            for e in ents:
                ent_df[e] += 1

        max_df = max(5, int(n_chunks * 0.12))
        for e, df in ent_df.items():
            if 2 <= df <= max_df:
                self.entity_idf[e] = math.log((n_chunks + 1.0) / (df + 1.0)) + 1.0

        self.chunk_entities = [[] for _ in range(n_chunks)]
        for cid, ents in enumerate(raw_chunk_ents):
            weighted: List[Tuple[str, float]] = []
            for e in ents:
                idf = self.entity_idf.get(e)
                if idf is not None:
                    weighted.append((e, idf))
                    self.entity_to_chunks[e].append((cid, idf))
            # Normalize outgoing weights from chunk -> entities
            tot = sum(w for _, w in weighted)
            if tot > 0:
                self.chunk_entities[cid] = [(e, w / tot) for e, w in weighted]

        # Normalize outgoing weights from entity -> chunks
        for e, postings in list(self.entity_to_chunks.items()):
            tot = sum(w for _, w in postings)
            if tot > 0:
                self.entity_to_chunks[e] = [(cid, w / tot) for cid, w in postings]

        # Build lightweight corpus term IDF for query-time lexical bridge expansion
        term_df: Counter = Counter()
        for c in self.chunks:
            uniq = {
                re.sub(r"[^a-z0-9]", "", w.lower())
                for w in WORD_RE.findall(c.body)
            }
            for t in uniq:
                if len(t) >= 3 and t not in STOPWORDS:
                    term_df[t] += 1
        max_term_df = max(10, int(n_chunks * 0.15))
        for t, df in term_df.items():
            if 2 <= df <= max_term_df:
                self.term_idf[t] = math.log((n_chunks + 1.0) / (df + 1.0)) + 1.0

    def build_dense_index(
        self,
        client: OpenAICompatibleClient,
        embed_model: str,
        dimensions: Optional[int] = None,
        batch_size: int = 10,
    ) -> float:
        t0 = time.perf_counter()
        texts = [c.contextual_text for c in self.chunks]
        raw_vecs = client.embed_batch(
            model=embed_model,
            texts=texts,
            dimensions=dimensions,
            batch_size=batch_size,
        )
        # Pre-L2-normalize once so every query dot product runs in fast C `map(operator.mul)`
        self.chunk_vectors = [l2_normalize(v) for v in raw_vecs]
        return (time.perf_counter() - t0) * 1000.0

    # ------------------------------------------------------------------
    # Retrieval primitives
    # ------------------------------------------------------------------

    def search_fts_raw(self, query: str, top_k: int = 40) -> List[Tuple[int, float]]:
        fts_q = build_fts_or_query(query)
        if not fts_q:
            return []
        with self._fts_lock:
            rows = self._conn.execute(
                "SELECT chunk_id, bm25(chunks_raw_fts) AS score FROM chunks_raw_fts WHERE chunks_raw_fts MATCH ? ORDER BY score LIMIT ?",
                (fts_q, top_k),
            ).fetchall()
        return [(int(r[0]), -float(r[1])) for r in rows]

    def search_fts_meta(self, query: str, top_k: int = 40) -> List[Tuple[int, float]]:
        fts_q = build_fts_or_query(query)
        if not fts_q:
            return []
        with self._fts_lock:
            # Weight meta column slightly higher than raw body so source+date+title act as strong anchors
            rows = self._conn.execute(
                "SELECT chunk_id, bm25(chunks_meta_fts, 1.35, 1.0) AS score FROM chunks_meta_fts WHERE chunks_meta_fts MATCH ? ORDER BY score LIMIT ?",
                (fts_q, top_k),
            ).fetchall()
        return [(int(r[0]), -float(r[1])) for r in rows]

    def search_dense(
        self,
        query_vec: Sequence[float],
        top_k: int = 40,
    ) -> List[Tuple[int, float]]:
        if not self.chunk_vectors or not query_vec:
            return []
        qn = l2_normalize(query_vec)
        _mul = operator.mul
        _sum = sum
        _map = map
        scored = [
            (cid, _sum(_map(_mul, qn, vec)))
            for cid, vec in enumerate(self.chunk_vectors)
        ]
        scored.sort(key=lambda x: x[1], reverse=True)
        return scored[:top_k]

    def run_passage_entity_ppr(
        self,
        seed_weights: Dict[int, float],
        query_entities: Sequence[str],
        alpha: float = 0.55,
        iterations: int = 4,
        top_k: int = 40,
        frontier_cap: int = 250,
    ) -> List[Tuple[int, float]]:
        """HippoRAG 2-style Personalized PageRank over the Passage-Entity Bipartite Graph.

        Prunes tiny frontier probabilities each iteration so 4-hop propagation
        completes in ~10-15 ms on CPU with virtually identical top-40 rankings.
        """
        if not seed_weights:
            return []

        total_seed = sum(max(0.0, w) for w in seed_weights.values())
        if total_seed <= 0:
            return []
        p_chunk: Dict[int, float] = {cid: w / total_seed for cid, w in seed_weights.items() if w > 0}

        q_ent_set = {e for e in query_entities if e in self.entity_to_chunks}
        p_ent: Dict[str, float] = {}
        if q_ent_set:
            ent_tot = sum(self.entity_idf.get(e, 1.0) for e in q_ent_set)
            if ent_tot > 0:
                p_ent = {e: self.entity_idf.get(e, 1.0) / ent_tot for e in q_ent_set}

        r_chunk: Dict[int, float] = dict(p_chunk)

        for _ in range(iterations):
            # Step 1: Active Chunks -> Entities
            next_ent: Dict[str, float] = defaultdict(float)
            for e, pw in p_ent.items():
                next_ent[e] += alpha * pw
            for cid, mass in r_chunk.items():
                if mass < 1e-4:
                    continue
                edges = self.chunk_entities[cid]
                if not edges:
                    continue
                spread = (1.0 - alpha) * mass
                for e, w in edges:
                    next_ent[e] += spread * w

            # Keep top frontier entities for fast sparse propagation
            if len(next_ent) > frontier_cap:
                active_ents = sorted(next_ent.items(), key=lambda x: x[1], reverse=True)[:frontier_cap]
            else:
                active_ents = list(next_ent.items())

            # Step 2: Entities -> Chunks + intra-article adjacent chunk continuity
            next_chunk: Dict[int, float] = defaultdict(float)
            for cid, pw in p_chunk.items():
                next_chunk[cid] += alpha * pw

            for e, mass in active_ents:
                if mass < 1e-4:
                    continue
                postings = self.entity_to_chunks.get(e)
                if not postings:
                    continue
                spread = (1.0 - alpha) * 0.80 * mass
                for cid, w in postings:
                    next_chunk[cid] += spread * w

            for cid, mass in r_chunk.items():
                if mass < 1e-4:
                    continue
                c = self.chunks[cid]
                doc_chunks = self.doc_to_chunks[c.doc_id]
                pos = c.chunk_idx
                neighbors: List[int] = []
                if pos > 0:
                    neighbors.append(doc_chunks[pos - 1])
                if pos + 1 < len(doc_chunks):
                    neighbors.append(doc_chunks[pos + 1])
                if neighbors:
                    share = ((1.0 - alpha) * 0.20 * mass) / len(neighbors)
                    for nb in neighbors:
                        next_chunk[nb] += share

            if len(next_chunk) > frontier_cap:
                r_chunk = dict(sorted(next_chunk.items(), key=lambda x: x[1], reverse=True)[:frontier_cap])
            else:
                r_chunk = dict(next_chunk)

        ranked = sorted(r_chunk.items(), key=lambda x: x[1], reverse=True)
        return ranked[:top_k]

    # ------------------------------------------------------------------
    # Multi-Slot Query Decomposition (Deterministic Source/Date/Clause)
    # ------------------------------------------------------------------

    def decompose_query_slots(self, query: str) -> List[Dict[str, Any]]:
        """Decompose a multi-hop query into targeted sub-slots using corpus source vocabulary, dates, times, and clauses."""
        q_low = query.lower()

        source_hits: List[Tuple[int, int, str]] = []
        used_spans: List[Tuple[int, int]] = []
        for src in self.known_sources:
            src_low = src.lower()
            if len(src_low) < 3:
                continue
            for m in re.finditer(rf"(?<!\w){re.escape(src_low)}(?!\w)", q_low):
                s0, s1 = m.start(), m.end()
                if any(not (s1 <= u0 or s0 >= u1) for u0, u1 in used_spans):
                    continue
                used_spans.append((s0, s1))
                source_hits.append((s0, s1, src))
        source_hits.sort(key=lambda x: x[0])

        date_hits: List[Tuple[int, int, str]] = []
        for pat, fn in (
            (DATE_PATTERN_1, lambda m: (int(m.group(3)), MONTH_MAP[m.group(1).lower()], int(m.group(2)))),
            (DATE_PATTERN_2, lambda m: (int(m.group(3)), MONTH_MAP[m.group(2).lower()], int(m.group(1)))),
            (DATE_PATTERN_ISO, lambda m: (int(m.group(1)), int(m.group(2)), int(m.group(3)))),
        ):
            for m in pat.finditer(query):
                y, mo, d = fn(m)
                date_hits.append((m.start(), m.end(), f"{y:04d}-{mo:02d}-{d:02d}"))
        date_hits.sort(key=lambda x: x[0])

        time_hits: List[Tuple[int, int, str]] = [(m.start(), m.end(), m.group(1)) for m in TIME_PATTERN_HMS.finditer(query)]

        slots: List[Dict[str, Any]] = []

        # Case A: Multiple explicit source mentions
        if len(source_hits) >= 2:
            # Determine if sources are clustered tightly together (e.g. "both The Verge and TechCrunch")
            tight_group = (source_hits[-1][0] - source_hits[0][1]) < 45
            shared_ents = " ".join(extract_entities(query)[:6])
            for i, (s0, s1, src) in enumerate(source_hits):
                if tight_group:
                    # All sources share the full query topic; constrain each slot to its source
                    slot_date = date_hits[i][2] if i < len(date_hits) else (date_hits[0][2] if len(date_hits) == 1 else None)
                    slot_time = time_hits[i][2] if i < len(time_hits) else None
                    slot_query = f"{src} {slot_date or ''} {slot_time or ''} {query}".strip()
                else:
                    # Clean non-overlapping span starting right at this source mention until next source mention
                    left = s0 if i > 0 else 0
                    right = source_hits[i + 1][0] if i + 1 < len(source_hits) else len(query)
                    local_clause = query[left:right].strip()
                    # If the very first source appears late (after a shared intro), include intro context too
                    prefix_ctx = query[: source_hits[0][0]].strip() if (i > 0 and source_hits[0][0] > 35) else ""
                    slot_date = None
                    for d0, _d1, iso in date_hits:
                        if left <= d0 <= right:
                            slot_date = iso
                            break
                    slot_time = None
                    for t0, _t1, hms in time_hits:
                        if left <= t0 <= right:
                            slot_time = hms
                            break
                    slot_query = f"{src} {slot_date or ''} {slot_time or ''} {prefix_ctx} {local_clause} {shared_ents}".strip()
                slots.append({"query": slot_query, "source": src.lower(), "date": slot_date, "time": slot_time})
            return slots

        # Case B: Multiple explicit dates or HH:MM:SS timestamps
        if len(date_hits) >= 2 or len(time_hits) >= 2:
            src_only = source_hits[0][2].lower() if len(source_hits) == 1 else None
            anchors = date_hits if len(date_hits) >= 2 else time_hits
            is_date = len(date_hits) >= 2
            shared_ents = " ".join(extract_entities(query)[:6])
            for i, (a0, a1, val) in enumerate(anchors):
                left = anchors[i - 1][1] if i > 0 else 0
                right = anchors[i + 1][0] if i + 1 < len(anchors) else len(query)
                local_clause = query[left:right].strip()
                slot_query = f"{src_only or ''} {val} {local_clause} {shared_ents}".strip()
                slots.append(
                    {
                        "query": slot_query,
                        "source": src_only,
                        "date": val if is_date else None,
                        "time": val if not is_date else None,
                    }
                )
            return slots

        # Case C: Clause-based split on comparison/bridge keywords
        src_only = source_hits[0][2].lower() if len(source_hits) == 1 else None
        date_only = date_hits[0][2] if len(date_hits) == 1 else None
        time_only = time_hits[0][2] if len(time_hits) == 1 else None
        clauses = re.split(r"\b(?:and the|while the|whereas|compared to|as well as|versus|vs\.)\b", query, flags=re.IGNORECASE)
        if len(clauses) >= 2:
            shared_ents = " ".join(extract_entities(query)[:4])
            for cl in clauses[:3]:
                cl = cl.strip()
                if len(cl.split()) >= 4:
                    slots.append({"query": f"{cl} {shared_ents}".strip(), "source": src_only, "date": date_only, "time": time_only})
        elif src_only or date_only or time_only:
            slots.append({"query": query, "source": src_only, "date": date_only, "time": time_only})

        return slots

    def decompose_query_with_llm(
        self,
        query: str,
        client: OpenAICompatibleClient,
        decompose_model: str = "qwen-flash",
    ) -> List[Dict[str, Any]]:
        """Decompose a multi-hop query into 2-4 atomic search sub-queries with optional source/date/time constraints."""
        prompt = (
            "Decompose this multi-hop question into 2 to 4 concise atomic search sub-queries so a retriever can find "
            "each separate piece of evidence across different articles.\n"
            "Rules:\n"
            "1. Each sub-query targets ONE specific fact, event, claim, or article mentioned in the question.\n"
            "2. If the question describes an unnamed person/company/event via clues, keep the descriptive clues AND include obvious direct synonyms/canonical terms that would appear in news text.\n"
            "3. Extract explicit `source` (exact publication name if stated for this hop, else null), `date` (`YYYY-MM-DD` if stated, else null), and `time` (`HH:MM:SS` if stated, else null).\n"
            "Return strict JSON: {\"subqueries\": [{\"query\": \"...\", \"source\": null, \"date\": null, \"time\": null}]}\n\n"
            f"Question: {query}"
        )
        try:
            res = client.chat(
                model=decompose_model,
                messages=[
                    {"role": "system", "content": "You are a search query planner for multi-hop news retrieval. Output valid JSON only."},
                    {"role": "user", "content": prompt},
                ],
                temperature=0.0,
                max_tokens=450,
                json_mode=True,
            )
            raw = (res.content or "").strip()
            if raw.startswith("```"):
                raw = re.sub(r"^```(?:json)?\s*|\s*```$", "", raw)
            obj = json.loads(raw)
            subs = obj.get("subqueries", [])
            cleaned: List[Dict[str, Any]] = []
            for item in subs[:4]:
                if not isinstance(item, dict):
                    continue
                q_str = str(item.get("query") or "").strip()
                if not q_str:
                    continue
                src_raw = item.get("source")
                src_norm = None
                if isinstance(src_raw, str) and src_raw.strip():
                    # Match against corpus known sources if possible
                    sl = src_raw.strip().lower()
                    matched = next((ks.lower() for ks in self.known_sources if ks.lower() == sl or sl in ks.lower() or ks.lower() in sl), sl)
                    src_norm = matched
                date_raw = item.get("date")
                date_norm = str(date_raw).strip()[:10] if isinstance(date_raw, str) and re.match(r"20\d{2}-\d{2}-\d{2}", str(date_raw).strip()) else None
                time_raw = item.get("time")
                time_norm = str(time_raw).strip() if isinstance(time_raw, str) and re.match(r"\d{2}:\d{2}:\d{2}", str(time_raw).strip()) else None
                cleaned.append({"query": q_str, "source": src_norm, "date": date_norm, "time": time_norm})
            if cleaned:
                return cleaned
        except Exception:
            pass
        return self.decompose_query_slots(query)

    def retrieve_multihop_decomposed(
        self,
        query: str,
        top_k: int,
        client: OpenAICompatibleClient,
        embed_model: str,
        embed_dim: Optional[int],
        rerank_model: str,
        decompose_model: str = "qwen-flash",
    ) -> List[Dict[str, Any]]:
        """CoWiki Multi-Hop Decomposed Dense + BM25 + PPR + Per-Subquery Cross-Encoder Rerank."""
        # Step 1: Atomic sub-query decomposition (LLM + deterministic metadata safety check)
        subqueries = self.decompose_query_with_llm(query, client, decompose_model=decompose_model)
        if not subqueries:
            subqueries = [{"query": query, "source": None, "date": None, "time": None}]

        # Step 2: Batch-embed full query + all subqueries in a SINGLE API call
        all_q_texts = [query] + [sq["query"] for sq in subqueries]
        all_vecs = client.embed_batch(model=embed_model, texts=all_q_texts, dimensions=embed_dim, batch_size=10)
        full_vec = all_vecs[0]
        sub_vecs = all_vecs[1:]

        # Step 3: Per-subquery Hybrid Retrieval (Dense + Meta-BM25 + Metadata Boost) + Per-Subquery Rerank!
        per_sub_reranked: List[List[Tuple[int, float]]] = []
        global_rerank_best: Dict[int, float] = {}
        global_rrf: Dict[int, float] = defaultdict(float)

        for sq, svec in zip(subqueries, sub_vecs):
            sq_text = sq["query"]
            s_src = sq.get("source")
            s_date = sq.get("date")
            s_time = sq.get("time")

            local_scores: Dict[int, float] = defaultdict(float)
            d_hits = self.search_dense(svec, top_k=45)
            m_hits = self.search_fts_meta(f"{sq_text} {s_src or ''} {s_date or ''} {s_time or ''}".strip(), top_k=45)

            for rank, (cid, _) in enumerate(d_hits, start=1):
                local_scores[cid] += 1.5 / (30.0 + rank)
            for rank, (cid, _) in enumerate(m_hits, start=1):
                local_scores[cid] += 1.2 / (30.0 + rank)

            # Apply strong soft metadata alignment for this hop's source/date/time
            boosted: List[Tuple[int, float]] = []
            for cid, sc in local_scores.items():
                c = self.chunks[cid]
                mult = 1.0
                if s_src:
                    if c.source.lower() == s_src:
                        mult *= 1.75
                    else:
                        mult *= 0.40
                if s_date:
                    if c.published_iso == s_date:
                        mult *= 1.65
                if s_time:
                    if s_time in c.published_natural:
                        mult *= 2.0
                boosted.append((cid, sc * mult))
            boosted.sort(key=lambda x: x[1], reverse=True)

            # Rerank top-16 candidates specifically for THIS atomic sub-query
            top_cands = [cid for cid, _ in boosted[:16]]
            if top_cands:
                cand_texts = [self.chunks[cid].contextual_text for cid in top_cands]
                rr_query = f"{sq_text}"
                if s_src:
                    rr_query = f"[{s_src}] {rr_query}"
                if s_date:
                    rr_query = f"[{s_date}] {rr_query}"
                reranked = client.rerank(model=rerank_model, query=rr_query, documents=cand_texts, top_n=min(10, len(top_cands)))
                sub_ranked: List[Tuple[int, float]] = []
                for local_i, rscore in reranked:
                    cid = top_cands[local_i]
                    c = self.chunks[cid]
                    # Keep gentle metadata bonus so exact source/date matches stay on top of ties
                    adj = float(rscore)
                    if s_src and c.source.lower() == s_src:
                        adj += 0.06
                    if s_date and c.published_iso == s_date:
                        adj += 0.05
                    if s_time and s_time in c.published_natural:
                        adj += 0.10
                    sub_ranked.append((cid, adj))
                    if adj > global_rerank_best.get(cid, -1e9):
                        global_rerank_best[cid] = adj
                sub_ranked.sort(key=lambda x: x[1], reverse=True)
                per_sub_reranked.append(sub_ranked)
                for rank, (cid, _) in enumerate(sub_ranked, start=1):
                    global_rrf[cid] += 1.4 / (15.0 + rank)

        # Step 4: Full-Query + HippoRAG 2 PPR Bridge Discovery (catches unnamed bridge entities!)
        # Seed PPR with top reranked winners from every sub-query + full-query Dense/BM25 top hits
        ppr_seeds: Dict[int, float] = {}
        for sub_list in per_sub_reranked:
            for cid, rscore in sub_list[:3]:
                ppr_seeds[cid] = max(ppr_seeds.get(cid, 0.0), max(0.05, rscore))
        full_dense = self.search_dense(full_vec, top_k=25)
        full_bm25 = self.search_fts_meta(query, top_k=25)
        for rank, (cid, _) in enumerate(full_dense[:10], start=1):
            ppr_seeds[cid] = ppr_seeds.get(cid, 0.0) + 0.5 / (10.0 + rank)
        for rank, (cid, _) in enumerate(full_bm25[:10], start=1):
            ppr_seeds[cid] = ppr_seeds.get(cid, 0.0) + 0.4 / (10.0 + rank)

        ppr_hits = self.run_passage_entity_ppr(ppr_seeds, extract_entities(query), alpha=0.55, iterations=4, top_k=30)
        for rank, (cid, _) in enumerate(ppr_hits, start=1):
            global_rrf[cid] += 0.65 / (25.0 + rank)

        # Rerank any high-PPR / full-query bridge candidates not yet scored by sub-query rerankers
        unscored_bridge = [
            cid for cid, _ in sorted(global_rrf.items(), key=lambda x: x[1], reverse=True)
            if cid not in global_rerank_best
        ][:14]
        if unscored_bridge:
            b_texts = [self.chunks[cid].contextual_text for cid in unscored_bridge]
            b_rr = client.rerank(model=rerank_model, query=query, documents=b_texts, top_n=min(10, len(unscored_bridge)))
            for local_i, rscore in b_rr:
                cid = unscored_bridge[local_i]
                global_rerank_best[cid] = max(global_rerank_best.get(cid, -1e9), float(rscore) * 0.92)

        # Step 5: Multi-Hop Round-Robin Selection across Sub-Queries (guarantees every hop enters Top-10!)
        selected: List[Tuple[int, float]] = []
        selected_ids: Set[int] = set()
        doc_counts: Counter = Counter()

        # Round-robin top-1, then top-2, then top-3 from each sub-query (capping <=2 chunks per article)
        max_rounds = 4
        for rd in range(max_rounds):
            # Order subqueries by their best remaining score in this round so highest-confidence hop gets rank 1
            round_picks: List[Tuple[int, float]] = []
            for sub_list in per_sub_reranked:
                picked = None
                for cid, sc in sub_list:
                    doc_id = self.chunks[cid].doc_id
                    if cid not in selected_ids and doc_counts[doc_id] < 2:
                        picked = (cid, sc)
                        break
                if picked is not None:
                    round_picks.append(picked)
            round_picks.sort(key=lambda x: x[1], reverse=True)
            for cid, sc in round_picks:
                if len(selected) >= top_k:
                    break
                if cid in selected_ids:
                    continue
                doc_id = self.chunks[cid].doc_id
                if doc_counts[doc_id] >= 2:
                    continue
                selected.append((cid, global_rerank_best.get(cid, sc)))
                selected_ids.add(cid)
                doc_counts[doc_id] += 1
            if len(selected) >= top_k:
                break

        # Fill any remaining slots from global rerank + PPR pool
        remaining_pool = sorted(global_rerank_best.items(), key=lambda x: x[1], reverse=True)
        for max_per_doc in (2, 4, top_k):
            for cid, sc in remaining_pool:
                if len(selected) >= top_k:
                    break
                if cid in selected_ids:
                    continue
                doc_id = self.chunks[cid].doc_id
                if doc_counts[doc_id] >= max_per_doc:
                    continue
                selected.append((cid, sc))
                selected_ids.add(cid)
                doc_counts[doc_id] += 1
            if len(selected) >= top_k:
                break

        # Final ordering by cross-encoder relevance score maximizes MRR@10 & MAP@10 while preserving all hops in top-10!
        selected.sort(key=lambda x: x[1], reverse=True)
        return self._format_results(selected[:top_k])

    # ------------------------------------------------------------------
    # Query-Time Lexical Bridge Expansion (Pure CPU: Seed -> Bridge Terms -> Hop 2)
    # ------------------------------------------------------------------

    def extract_salient_bridge_terms(
        self,
        query: str,
        seed_hits: Sequence[Tuple[int, float]],
        term_limit: int = 12,
    ) -> List[Tuple[str, float, int]]:
        """Extract salient bridge terms & phrases from top seed passages not already in the query.

        Scores each term by `local_tf * corpus_idf * query_sentence_cooccurrence * seed_weight`.
        Returns list of `(term_or_phrase, score, origin_chunk_id)`.
        """
        q_tokens = {
            re.sub(r"[^a-z0-9]", "", w.lower())
            for w in WORD_RE.findall(query)
            if len(w) >= 2
        }
        q_tokens -= STOPWORDS
        if not seed_hits:
            return []

        term_scores: Dict[str, float] = defaultdict(float)
        term_origin: Dict[str, int] = {}

        max_seed = max((abs(s) for _, s in seed_hits), default=1.0) or 1.0
        for rank, (cid, raw_sc) in enumerate(seed_hits[:8], start=1):
            c = self.chunks[cid]
            seed_w = max(0.25, (raw_sc / max_seed)) * (1.0 / (1.0 + 0.15 * (rank - 1)))
            sents = [s.strip() for s in SENTENCE_SPLIT_RE.split(f"{c.title}. {c.body}") if s.strip()]
            for sent in sents:
                s_words = [re.sub(r"[^a-z0-9]", "", w.lower()) for w in WORD_RE.findall(sent)]
                s_set = {w for w in s_words if len(w) >= 3 and w not in STOPWORDS}
                # Sentences sharing query anchors are far more likely to contain the true bridge entity
                cooccur = 1.75 if (s_set & q_tokens) else 1.0

                # 1. Distinctive single terms weighted by TF * IDF
                local_tf = Counter(w for w in s_words if w in self.term_idf and w not in q_tokens)
                for term, tf in local_tf.items():
                    sc = (1.0 + math.log(tf)) * self.term_idf[term] * cooccur * seed_w
                    if sc > term_scores[term]:
                        term_origin[term] = cid
                    term_scores[term] += sc

                # 2. Capitalized multi-word entity phrases from the same sentence
                for ent in extract_entities(sent):
                    if ent in self.entity_idf:
                        ent_parts = {re.sub(r"[^a-z0-9]", "", p) for p in ent.split()}
                        if ent_parts and ent_parts.issubset(q_tokens):
                            continue
                        sc = 1.45 * self.entity_idf[ent] * cooccur * seed_w
                        if sc > term_scores[ent]:
                            term_origin[ent] = cid
                        term_scores[ent] += sc

        ranked = sorted(term_scores.items(), key=lambda x: x[1], reverse=True)
        out: List[Tuple[str, float, int]] = []
        seen_norm: Set[str] = set()
        for term, sc in ranked:
            norm = re.sub(r"[^a-z0-9 ]", "", term.lower()).strip()
            if not norm or norm in seen_norm:
                continue
            seen_norm.add(norm)
            out.append((term, sc, term_origin[term]))
            if len(out) >= term_limit:
                break
        return out

    def expand_lexical_bridge(
        self,
        query: str,
        seed_hits: Sequence[Tuple[int, float]],
        term_limit: int = 12,
        per_term_k: int = 8,
    ) -> List[Tuple[int, float]]:
        """Run bounded second-hop FTS5 retrieval keyed by salient bridge terms extracted from seed chunks."""
        bridge_terms = self.extract_salient_bridge_terms(query, seed_hits, term_limit=term_limit)
        if not bridge_terms:
            return []

        seen_seeds = {cid for cid, _ in seed_hits[:10]}
        # Keep top distinctive original query anchors for mixed scoring
        q_anchors = [
            re.sub(r"[^a-z0-9]", "", w.lower())
            for w in WORD_RE.findall(query)
        ]
        q_anchors = [w for w in q_anchors if len(w) >= 3 and w not in STOPWORDS][:10]

        scores: Dict[int, float] = defaultdict(float)
        for t_rank, (term, _t_score, origin_cid) in enumerate(bridge_terms, start=1):
            parts = [re.sub(r"[^a-z0-9]", "", p.lower()) for p in term.split()]
            parts = [p for p in parts if len(p) >= 2]
            if not parts:
                continue
            # Require the bridge term (AND phrase tokens) while optionally boosting original query anchors
            req_clause = " AND ".join(f'"{p}"' for p in parts[:3])
            if q_anchors:
                opt_clause = " OR ".join(f'"{a}"' for a in q_anchors[:6])
                fts_expr = f"({req_clause}) AND ({opt_clause})"
            else:
                fts_expr = req_clause

            with self._fts_lock:
                rows = self._conn.execute(
                    "SELECT chunk_id, bm25(chunks_meta_fts, 1.35, 1.0) AS score "
                    "FROM chunks_meta_fts WHERE chunks_meta_fts MATCH ? ORDER BY score LIMIT ?",
                    (fts_expr, per_term_k),
                ).fetchall()
                non_seed_rows = [r for r in rows if int(r[0]) not in seen_seeds]
                if not non_seed_rows and q_anchors:
                    # Fallback to bridge term alone when combined AND only matched the seed itself
                    rows = self._conn.execute(
                        "SELECT chunk_id, bm25(chunks_meta_fts, 1.35, 1.0) AS score "
                        "FROM chunks_meta_fts WHERE chunks_meta_fts MATCH ? ORDER BY score LIMIT ?",
                        (req_clause, per_term_k),
                    ).fetchall()

            origin_doc = self.chunks[origin_cid].doc_id
            for rank, (cid, _bm) in enumerate(rows, start=1):
                cid = int(cid)
                if cid in seen_seeds:
                    continue
                # Slight bonus for cross-document hops (true multi-hop bridge!)
                cross_bonus = 1.25 if self.chunks[cid].doc_id != origin_doc else 0.85
                scores[cid] += (cross_bonus / (12.0 + t_rank)) * (1.0 / (10.0 + rank))

        ranked = sorted(scores.items(), key=lambda x: x[1], reverse=True)
        return ranked[:35]

    def decompose_query_with_seed_context(
        self,
        query: str,
        seed_hits: Sequence[Dict[str, Any]],
        client: OpenAICompatibleClient,
        decompose_model: str = "qwen-flash",
    ) -> List[Dict[str, Any]]:
        """Seed-grounded Iterative Bridge-Entity Decomposition (IRCoT / DeFT-RAG style).

        Inspects Hop-1 seed passages first so any hidden/unnamed entity (person, company,
        event) revealed in Hop-1 is explicitly injected into every Hop-2 atomic sub-query!
        """
        seed_lines = []
        for i, h in enumerate(seed_hits[:4], start=1):
            seed_lines.append(
                f"[Seed {i} | {h['source']} | {h['published_at']} | {h['title']}]\n{h['text'][:260]}"
            )
        seed_block = "\n\n".join(seed_lines)
        prompt = (
            "You are a multi-hop retrieval planner executing Hop 2 after an initial search.\n"
            "Given the user question and the top Hop-1 retrieved snippets:\n"
            "1. Identify any key **bridge entity** (person, company, organization, product, or event) revealed by the Hop-1 snippets "
            "that was unnamed or only implicitly described in the question.\n"
            "2. Produce 2 to 4 concise atomic search sub-queries covering EVERY separate fact/article needed to answer the question.\n"
            "3. Explicitly include the revealed bridge entity name inside each sub-query where relevant, PLUS extract any explicit "
            "`source` (publication name), `date` (`YYYY-MM-DD`), and `time` (`HH:MM:SS`) required for that hop.\n"
            "Return strict JSON: {\"bridge_entities\": [...], \"subqueries\": [{\"query\": \"...\", \"source\": null, \"date\": null, \"time\": null}]}\n\n"
            f"Question: {query}\n\nHop-1 Retrieved Snippets:\n{seed_block}"
        )
        try:
            res = client.chat(
                model=decompose_model,
                messages=[
                    {"role": "system", "content": "You are an iterative multi-hop query planner. Output valid JSON only."},
                    {"role": "user", "content": prompt},
                ],
                temperature=0.0,
                max_tokens=500,
                json_mode=True,
            )
            raw = (res.content or "").strip()
            if raw.startswith("```"):
                raw = re.sub(r"^```(?:json)?\s*|\s*```$", "", raw)
            obj = json.loads(raw)
            subs = obj.get("subqueries", [])
            cleaned: List[Dict[str, Any]] = []
            for item in subs[:4]:
                if not isinstance(item, dict):
                    continue
                q_str = str(item.get("query") or "").strip()
                if not q_str:
                    continue
                src_raw = item.get("source")
                src_norm = None
                if isinstance(src_raw, str) and src_raw.strip():
                    sl = src_raw.strip().lower()
                    src_norm = next((ks.lower() for ks in self.known_sources if ks.lower() == sl or sl in ks.lower() or ks.lower() in sl), sl)
                date_raw = item.get("date")
                date_norm = str(date_raw).strip()[:10] if isinstance(date_raw, str) and re.match(r"20\d{2}-\d{2}-\d{2}", str(date_raw).strip()) else None
                time_raw = item.get("time")
                time_norm = str(time_raw).strip() if isinstance(time_raw, str) and re.match(r"\d{2}:\d{2}:\d{2}", str(time_raw).strip()) else None
                cleaned.append({"query": q_str, "source": src_norm, "date": date_norm, "time": time_norm})
            if cleaned:
                return cleaned
        except Exception:
            pass
        return self.decompose_query_with_llm(query, client, decompose_model=decompose_model)

    def retrieve_iterative_bridge_fusion(
        self,
        query: str,
        top_k: int,
        client: OpenAICompatibleClient,
        embed_model: str,
        embed_dim: Optional[int],
        rerank_model: str,
        decompose_model: str = "qwen-flash",
    ) -> List[Dict[str, Any]]:
        """CoWiki Iterative Bridge-Entity + Query-Time Lexical Bridge + Dual-Granularity Rerank Fusion.

        - Hop 1: Fast full-query `hybrid_dense_ppr_rerank` produces high-precision seeds.
        - Hop 2A (CPU): Query-time lexical bridge (`seed -> salient IDF bridge terms -> FTS5`)
          harvests unlinked cross-document hops at ~10 ms / $0.
        - Hop 2B (Planner): Seed-grounded bridge-entity decomposition injects newly discovered
          unnamed entities into atomic per-hop sub-queries.
        - Hop 3: Per-hop Dense + Meta-BM25 + Lexical-Bridge + Cross-Encoder Rerank fused cleanly
          with Hop-1 global rerank winners via Reciprocal Rank + Guaranteed Per-Hop Diversity.
        """
        # Hop 1: High-precision full-query seeds
        hop1_hits = self.retrieve(
            query=query,
            method="hybrid_dense_ppr_rerank",
            top_k=12,
            client=client,
            embed_model=embed_model,
            embed_dim=embed_dim,
            rerank_model=rerank_model,
        )
        hop1_pairs = [(int(h["chunk_id"]), float(h["score"])) for h in hop1_hits]

        # Hop 2A: Pure-CPU Query-Time Lexical Bridge Expansion from top Hop-1 seeds
        lex_bridge_hits = self.expand_lexical_bridge(query, hop1_pairs[:6], term_limit=12, per_term_k=8)

        # Hop 2B: Seed-Grounded Iterative Bridge-Entity Decomposition
        subqueries = self.decompose_query_with_seed_context(
            query=query,
            seed_hits=hop1_hits[:4],
            client=client,
            decompose_model=decompose_model,
        )
        sub_texts = [sq["query"] for sq in subqueries]
        sub_vecs = client.embed_batch(model=embed_model, texts=sub_texts, dimensions=embed_dim, batch_size=10) if sub_texts else []

        # Hop 3: Per-Hop Retrieval + Per-Hop Cross-Encoder Rerank
        per_sub_reranked: List[List[Tuple[int, float]]] = []
        best_sub_score: Dict[int, float] = {}
        lex_bridge_rank = {cid: rank for rank, (cid, _) in enumerate(lex_bridge_hits, start=1)}

        for sq, svec in zip(subqueries, sub_vecs):
            sq_text = sq["query"]
            s_src = sq.get("source")
            s_date = sq.get("date")
            s_time = sq.get("time")

            local_scores: Dict[int, float] = defaultdict(float)
            for rank, (cid, _) in enumerate(self.search_dense(svec, top_k=45), start=1):
                local_scores[cid] += 1.5 / (30.0 + rank)
            for rank, (cid, _) in enumerate(self.search_fts_meta(f"{sq_text} {s_src or ''} {s_date or ''} {s_time or ''}".strip(), top_k=45), start=1):
                local_scores[cid] += 1.2 / (30.0 + rank)
            # Inject lexical bridge candidates matching this hop's metadata/entities
            for cid, lrank in lex_bridge_rank.items():
                local_scores[cid] += 0.55 / (20.0 + lrank)

            boosted: List[Tuple[int, float]] = []
            for cid, sc in local_scores.items():
                c = self.chunks[cid]
                mult = 1.0
                if s_src:
                    mult *= 1.80 if c.source.lower() == s_src else 0.38
                if s_date and c.published_iso == s_date:
                    mult *= 1.70
                if s_time and s_time in c.published_natural:
                    mult *= 2.0
                boosted.append((cid, sc * mult))
            boosted.sort(key=lambda x: x[1], reverse=True)

            top_cands = [cid for cid, _ in boosted[:16]]
            if top_cands:
                cand_texts = [self.chunks[cid].contextual_text for cid in top_cands]
                rr_query = sq_text
                if s_src:
                    rr_query = f"[{s_src}] {rr_query}"
                if s_date:
                    rr_query = f"[{s_date}] {rr_query}"
                reranked = client.rerank(model=rerank_model, query=rr_query, documents=cand_texts, top_n=min(8, len(top_cands)))
                sub_ranked: List[Tuple[int, float]] = []
                for local_i, rscore in reranked:
                    cid = top_cands[local_i]
                    c = self.chunks[cid]
                    adj = float(rscore)
                    if s_src and c.source.lower() == s_src:
                        adj += 0.06
                    if s_date and c.published_iso == s_date:
                        adj += 0.05
                    if s_time and s_time in c.published_natural:
                        adj += 0.10
                    sub_ranked.append((cid, adj))
                    if adj > best_sub_score.get(cid, -1e9):
                        best_sub_score[cid] = adj
                sub_ranked.sort(key=lambda x: x[1], reverse=True)
                per_sub_reranked.append(sub_ranked)

        # Dual-Granularity Fusion: RRF of Hop-1 Full-Query Rerank + Per-Hop Rerank + Lexical Bridge
        fused: Dict[int, float] = defaultdict(float)
        for rank, (cid, _) in enumerate(hop1_pairs, start=1):
            fused[cid] += 1.20 / (8.0 + rank)
        for sub_list in per_sub_reranked:
            w_sub = 1.65 / max(1, len(per_sub_reranked))
            for rank, (cid, _) in enumerate(sub_list, start=1):
                fused[cid] += w_sub / (6.0 + rank)
        for rank, (cid, _) in enumerate(lex_bridge_hits[:15], start=1):
            fused[cid] += 0.30 / (18.0 + rank)

        # Guaranteed Multi-Hop Selection:
        # 1) Lock in top-1 reranked winner of EVERY sub-query (maximizes AllGold@10 & EvRec@10!)
        # 2) Lock in Hop-1 #1 winner (protects MRR@10 & Hits@4!)
        # 3) Fill remaining slots by fused score with soft <=2 chunks/article cap
        selected: List[Tuple[int, float]] = []
        seen: Set[int] = set()
        doc_counts: Counter = Counter()

        if hop1_pairs:
            cid0 = hop1_pairs[0][0]
            selected.append((cid0, fused[cid0] + 0.02))
            seen.add(cid0)
            doc_counts[self.chunks[cid0].doc_id] += 1

        # Pick top-1 (then top-2 if <=3 subqueries) from each sub-query
        for pick_round in (0, 1):
            if pick_round == 1 and len(per_sub_reranked) > 3:
                break
            for sub_list in per_sub_reranked:
                if len(selected) >= top_k:
                    break
                for cid, sc in sub_list:
                    if sc < 0.25 and pick_round == 1:
                        break
                    did = self.chunks[cid].doc_id
                    if cid not in seen and doc_counts[did] < 2:
                        selected.append((cid, fused[cid]))
                        seen.add(cid)
                        doc_counts[did] += 1
                        break

        ranked_all = sorted(fused.items(), key=lambda x: x[1], reverse=True)
        for max_per_doc in (2, 4, top_k):
            for cid, sc in ranked_all:
                if len(selected) >= top_k:
                    break
                if cid in seen:
                    continue
                did = self.chunks[cid].doc_id
                if doc_counts[did] >= max_per_doc:
                    continue
                selected.append((cid, sc))
                seen.add(cid)
                doc_counts[did] += 1
            if len(selected) >= top_k:
                break

        selected.sort(key=lambda x: x[1], reverse=True)
        return self._format_results(selected[:top_k])

    def retrieve_dual_rerank_fusion(
        self,
        query: str,
        top_k: int,
        client: OpenAICompatibleClient,
        embed_model: str,
        embed_dim: Optional[int],
        rerank_model: str,
        decompose_model: str = "qwen-flash",
    ) -> List[Dict[str, Any]]:
        """Dual-Granularity Fusion combining Full-Query Cross-Encoder Rerank + Decomposed Sub-Query Rerank + PPR.

        Preserves the full-query reranker's global precision (`MRR@10` & `Hits@4`) while
        retaining per-hop coverage (`Hits@10`, `AllGold@10`, `EvidenceRecall@10`).
        """
        full_hits = self.retrieve(
            query=query,
            method="hybrid_dense_ppr_rerank",
            top_k=12,
            client=client,
            embed_model=embed_model,
            embed_dim=embed_dim,
            rerank_model=rerank_model,
        )
        decomp_hits = self.retrieve_multihop_decomposed(
            query=query,
            top_k=12,
            client=client,
            embed_model=embed_model,
            embed_dim=embed_dim,
            rerank_model=rerank_model,
            decompose_model=decompose_model,
        )

        # Reciprocal Rank Fusion weighted slightly toward full-query for rank-1 precision + decomposed for hop breadth
        rrf: Dict[int, float] = defaultdict(float)
        for rank, item in enumerate(full_hits, start=1):
            rrf[int(item["chunk_id"])] += 1.15 / (8.0 + rank)
        for rank, item in enumerate(decomp_hits, start=1):
            rrf[int(item["chunk_id"])] += 1.00 / (8.0 + rank)

        ranked = sorted(rrf.items(), key=lambda x: x[1], reverse=True)
        # Soft per-article cap <=2 chunks first so top-10 spans multiple articles cleanly
        selected: List[Tuple[int, float]] = []
        seen: Set[int] = set()
        doc_counts: Counter = Counter()
        for max_per_doc in (2, 4, top_k):
            for cid, sc in ranked:
                if len(selected) >= top_k:
                    break
                if cid in seen:
                    continue
                did = self.chunks[cid].doc_id
                if doc_counts[did] >= max_per_doc:
                    continue
                selected.append((cid, sc))
                seen.add(cid)
                doc_counts[did] += 1
            if len(selected) >= top_k:
                break
        return self._format_results(selected[:top_k])

    # ------------------------------------------------------------------
    # Unified Retrieve API (supports clean ablations)
    # ------------------------------------------------------------------

    def retrieve(
        self,
        query: str,
        method: str = "bm25_okf_ppr_slots",
        top_k: int = 10,
        client: Optional[OpenAICompatibleClient] = None,
        embed_model: Optional[str] = None,
        embed_dim: Optional[int] = None,
        rerank_model: Optional[str] = None,
        decompose_model: str = "qwen-flash",
        extra_subqueries: Optional[Sequence[str]] = None,
    ) -> List[Dict[str, Any]]:
        """Retrieve top_k fair <=256-token chunks under the requested ablation method."""
        if method == "hybrid_iterative_bridge_fusion":
            if not (client and embed_model and rerank_model and self.chunk_vectors):
                raise ValueError("hybrid_iterative_bridge_fusion requires dense index, client, embed_model, and rerank_model")
            return self.retrieve_iterative_bridge_fusion(
                query=query,
                top_k=top_k,
                client=client,
                embed_model=embed_model,
                embed_dim=embed_dim,
                rerank_model=rerank_model,
                decompose_model=decompose_model,
            )

        if method == "bm25_okf_lexical_bridge":
            meta_hits = self.search_fts_meta(query, top_k=25)
            seed_ids = {cid for cid, _ in meta_hits[:6]}
            bridge_hits = self.expand_lexical_bridge(query, meta_hits[:6], term_limit=10, per_term_k=8)
            rrf: Dict[int, float] = defaultdict(float)
            for rank, (cid, _) in enumerate(meta_hits, start=1):
                rrf[cid] += 1.60 / (12.0 + rank)
            for rank, (cid, _) in enumerate(bridge_hits, start=1):
                # Subordinate bridge weight ensures unreranked 2nd-hop hits complement
                # rather than evict high-precision direct seeds.
                rrf[cid] += 0.42 / (28.0 + rank)
            # Protect top-2 direct seeds in-order, then fill remaining slots with soft
            # per-article diversity (<=2 chunks/article) to maximize multi-hop coverage.
            selected: List[Tuple[int, float]] = []
            seen: Set[int] = set()
            doc_counts: Counter = Counter()
            for cid, _ in meta_hits[:2]:
                selected.append((cid, rrf[cid]))
                seen.add(cid)
                doc_counts[self.chunks[cid].doc_id] += 1
            ranked = sorted(rrf.items(), key=lambda x: x[1], reverse=True)
            for max_per_doc in (2, top_k):
                for cid, sc in ranked:
                    if len(selected) >= top_k:
                        break
                    if cid in seen:
                        continue
                    did = self.chunks[cid].doc_id
                    if doc_counts[did] >= max_per_doc:
                        continue
                    selected.append((cid, sc))
                    seen.add(cid)
                    doc_counts[did] += 1
                if len(selected) >= top_k:
                    break
            return self._format_results(selected[:top_k])

        if method == "hybrid_dual_rerank_fusion":
            if not (client and embed_model and rerank_model and self.chunk_vectors):
                raise ValueError("hybrid_dual_rerank_fusion requires dense index, client, embed_model, and rerank_model")
            return self.retrieve_dual_rerank_fusion(
                query=query,
                top_k=top_k,
                client=client,
                embed_model=embed_model,
                embed_dim=embed_dim,
                rerank_model=rerank_model,
                decompose_model=decompose_model,
            )

        if method == "hybrid_multihop_decomposed_rerank":
            if not (client and embed_model and rerank_model and self.chunk_vectors):
                raise ValueError("hybrid_multihop_decomposed_rerank requires dense index, client, embed_model, and rerank_model")
            return self.retrieve_multihop_decomposed(
                query=query,
                top_k=top_k,
                client=client,
                embed_model=embed_model,
                embed_dim=embed_dim,
                rerank_model=rerank_model,
                decompose_model=decompose_model,
            )

        if method == "bm25_raw":
            hits = self.search_fts_raw(query, top_k=top_k)
            return self._format_results(hits)

        if method == "bm25_okf_meta":
            hits = self.search_fts_meta(query, top_k=top_k)
            return self._format_results(hits)

        # ---- Stage 1: Multi-channel RRF Fusion (Meta-BM25 + Raw-BM25 + Slots + Optional Dense) ----
        rrf_k = 40.0
        fused: Dict[int, float] = defaultdict(float)

        meta_hits = self.search_fts_meta(query, top_k=45)
        raw_hits = self.search_fts_raw(query, top_k=35)
        for rank, (cid, _) in enumerate(meta_hits, start=1):
            fused[cid] += 1.4 / (rrf_k + rank)
        for rank, (cid, _) in enumerate(raw_hits, start=1):
            fused[cid] += 0.9 / (rrf_k + rank)

        # Optional Dense Embedding channel
        query_vec: Optional[List[float]] = None
        if method in ("hybrid_dense_ppr", "hybrid_dense_ppr_rerank") and self.chunk_vectors and client and embed_model:
            vecs = client.embed_batch(model=embed_model, texts=[query], dimensions=embed_dim, batch_size=1)
            query_vec = vecs[0] if vecs else None
            if query_vec:
                dense_hits = self.search_dense(query_vec, top_k=45)
                for rank, (cid, _) in enumerate(dense_hits, start=1):
                    fused[cid] += 1.5 / (rrf_k + rank)

        # Multi-Slot Decomposition channel (critical for multi-source / temporal / comparison hops!)
        slots = self.decompose_query_slots(query)
        slot_top_chunks: List[List[int]] = []
        if slots:
            slot_weight = 1.6 / max(1, len(slots))
            for slot in slots:
                s_hits = self.search_fts_meta(slot["query"], top_k=50)
                # Apply strict metadata boost when slot specifies an explicit source or date
                s_src = slot.get("source")
                s_date = slot.get("date")
                s_time = slot.get("time")
                rescored: List[Tuple[int, float]] = []
                for rank, (cid, score) in enumerate(s_hits, start=1):
                    c = self.chunks[cid]
                    bonus = 1.0
                    if s_src and c.source.lower() == s_src:
                        bonus *= 1.65
                    elif s_src and c.source.lower() != s_src:
                        bonus *= 0.45
                    if s_date and c.published_iso == s_date:
                        bonus *= 1.60
                    if s_time and s_time in c.published_natural:
                        bonus *= 1.85
                    rescored.append((cid, (1.0 / (25.0 + rank)) * bonus))
                rescored.sort(key=lambda x: x[1], reverse=True)
                slot_top_chunks.append([cid for cid, _ in rescored[:6]])
                for rank, (cid, _) in enumerate(rescored[:25], start=1):
                    fused[cid] += slot_weight / (25.0 + rank)

        # Optional LLM-generated subqueries (if provided)
        if extra_subqueries:
            sub_w = 1.2 / len(extra_subqueries)
            for sq in extra_subqueries:
                sq_hits = self.search_fts_meta(sq, top_k=25)
                for rank, (cid, _) in enumerate(sq_hits, start=1):
                    fused[cid] += sub_w / (30.0 + rank)
                if query_vec is not None and client and embed_model and self.chunk_vectors:
                    sq_vec = client.embed_batch(model=embed_model, texts=[sq], dimensions=embed_dim, batch_size=1)[0]
                    for rank, (cid, _) in enumerate(self.search_dense(sq_vec, top_k=25), start=1):
                        fused[cid] += sub_w / (30.0 + rank)

        # ---- Stage 2: Passage-Entity Graph PPR (HippoRAG 2 style) ----
        seed_ranked = sorted(fused.items(), key=lambda x: x[1], reverse=True)[:15]
        seed_map = {cid: score for cid, score in seed_ranked}
        q_entities = extract_entities(query)
        ppr_hits = self.run_passage_entity_ppr(seed_map, q_entities, alpha=0.55, iterations=4, top_k=40)
        for rank, (cid, _) in enumerate(ppr_hits, start=1):
            fused[cid] += 0.70 / (35.0 + rank)

        candidates = sorted(fused.items(), key=lambda x: x[1], reverse=True)[:35]

        # ---- Stage 3: Optional Cross-Encoder Reranker ----
        if method == "hybrid_dense_ppr_rerank" and client and rerank_model and candidates:
            cand_ids = [cid for cid, _ in candidates[:28]]
            cand_texts = [self.chunks[cid].contextual_text for cid in cand_ids]
            reranked = client.rerank(
                model=rerank_model,
                query=query,
                documents=cand_texts,
                top_n=min(20, len(cand_ids)),
            )
            # Fuse reranker score with prior RRF+PPR rank so multi-slot diversity is preserved
            final_scores: Dict[int, float] = {}
            for r_rank, (local_idx, rel_score) in enumerate(reranked, start=1):
                cid = cand_ids[local_idx]
                prior = fused.get(cid, 0.0)
                final_scores[cid] = 0.72 * rel_score + 0.28 * (1.0 / (10.0 + r_rank)) + 0.15 * prior
            candidates = sorted(final_scores.items(), key=lambda x: x[1], reverse=True)

        # ---- Stage 4: Multi-Article / Multi-Slot Diverse Top-K Selection ----
        # Prevent a single long roundup article from taking >2 slots while multi-hop evidence sits in other articles
        selected: List[Tuple[int, float]] = []
        selected_ids: Set[int] = set()
        doc_counts: Counter = Counter()
        cand_score_map = dict(candidates)

        # First reserve the top-1 highest-scoring candidate from each distinct detected slot (if in top pool)
        if len(slot_top_chunks) >= 2:
            for s_list in slot_top_chunks:
                for cid in s_list:
                    doc_id = self.chunks[cid].doc_id
                    if cid not in selected_ids and doc_counts[doc_id] < 2:
                        selected.append((cid, cand_score_map.get(cid, fused.get(cid, 0.0))))
                        selected_ids.add(cid)
                        doc_counts[doc_id] += 1
                        break

        # Fill remaining slots by score with soft cap (<=2 chunks per article first, then relax if needed)
        for max_per_doc in (2, 4, top_k):
            for cid, score in candidates:
                if len(selected) >= top_k:
                    break
                if cid in selected_ids:
                    continue
                doc_id = self.chunks[cid].doc_id
                if doc_counts[doc_id] >= max_per_doc:
                    continue
                selected.append((cid, score))
                selected_ids.add(cid)
                doc_counts[doc_id] += 1
            if len(selected) >= top_k:
                break

        # Re-sort selected top-K by score so MRR/MAP stay maximal
        selected.sort(key=lambda x: x[1], reverse=True)
        return self._format_results(selected[:top_k])

    def _format_results(self, hits: Sequence[Tuple[int, float]]) -> List[Dict[str, Any]]:
        out: List[Dict[str, Any]] = []
        for cid, score in hits:
            c = self.chunks[cid]
            out.append(
                {
                    "chunk_id": c.chunk_id,
                    "doc_id": c.doc_id,
                    "title": c.title,
                    "source": c.source,
                    "published_at": c.published_iso,
                    "url": c.url,
                    "score": round(float(score), 6),
                    "body_tokens": c.body_tokens,
                    # Strictly the <=256-token body chunk (zero gaming!)
                    "text": c.body,
                }
            )
        return out
