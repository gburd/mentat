# Property graph views (SQL/PGQ)

SQL/PGQ (ISO/IEC 9075-16, Property Graph Queries) queries tables with graph
patterns: `CREATE PROPERTY GRAPH` and `GRAPH_TABLE`.

**No released PostgreSQL has it.**  It was in the PostgreSQL 19 betas, and was
[taken out][revert] before 19.0.  `mentat.has_pg19_graph()` is false on every
released version, and the text that `mentat.create_property_graph_ddl` makes
doesn't run there.  The vertex and edge views work on every version, and are
useful without SQL/PGQ: as tables of entities and of references for your own SQL.

[revert]: https://git.postgresql.org/gitweb/?p=postgresql.git;a=commit;h=2b9e1aff4d3d933ae8ee377fef22c2af9c7797e8

## Data-model fit

SQL/PGQ expects:

- **Vertex tables**: typed entity tables, one row per entity, with
  named columns becoming vertex properties.
- **Edge tables**: rows representing relationships, with explicit
  SOURCE / DESTINATION foreign-key references.

pg_mentat's narrow datom tables are EAV-shaped (`e`, `a`, `v`, `tx`,
`added`) — there's no built-in entity-typed view. The integration
materializes vertex and edge **views** from named attributes:

| Attribute kind | View shape | Use as |
|:---|:---|:---|
| `:db.type/string` etc. | `(e BIGINT, label TEXT)` | Vertex table |
| `:db.type/ref` | `(id BIGINT, src BIGINT, dst BIGINT, label TEXT)` | Edge table |

Each registered attribute becomes one view; users compose them into a
property graph by name.

## Quick start

```sql
CREATE EXTENSION pg_mentat;

-- Define schema with a ref-type attribute (the edge).
SELECT mentat.t('[
  {:db/ident :person/name     :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
  {:db/ident :company/name    :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
  {:db/ident :person/employer :db/valueType :db.type/ref    :db/cardinality :db.cardinality/one}
]');

-- Materialize vertex views (one per entity-attr).
SELECT mentat.create_vertex_view(':person/name');
-- => 'mentat.v__person_name'
SELECT mentat.create_vertex_view(':company/name');
-- => 'mentat.v__company_name'

-- Materialize an edge view (must be ref-typed).
SELECT mentat.create_edge_view(':person/employer');
-- => 'mentat.e__person_employer'

-- Generate the CREATE PROPERTY GRAPH DDL. Returns text, which no released
-- PostgreSQL can execute.
SELECT mentat.create_property_graph_ddl(
  'social',
  ARRAY[':person/name', ':company/name'],
  ARRAY[':person/employer']
);
```

Output:

```sql,ignore
CREATE PROPERTY GRAPH social
    VERTEX TABLES (
        mentat.v__person_name LABEL "person/name",
        mentat.v__company_name LABEL "company/name"
    )
    EDGE TABLES (
        mentat.e__person_employer
            SOURCE mentat.v__person_name
            DESTINATION mentat.v__person_name
            LABEL "person/employer"
    );
```

A PostgreSQL with SQL/PGQ would execute this DDL and then answer graph queries:

```sql,ignore
SELECT name FROM GRAPH_TABLE (social
  MATCH (p IS "person/name")-[IS "person/employer"]->(c IS "company/name")
  COLUMNS (c.label AS name));
```

## Helpers

| Function | Purpose |
|:---|:---|
| `mentat.has_pg19_graph()` | True if this server has SQL/PGQ. No released version has. |
| `mentat.create_vertex_view(:attr)` | Create / replace a vertex view for a value attribute: the entities that have a value for it now, with that value. Returns the qualified view name. |
| `mentat.create_edge_view(:attr)` | Create / replace an edge view for a ref-typed attribute: the references entities have now. Returns the qualified view name. |
| `mentat.drop_vertex_view(:attr)` | Drop the vertex view. Returns true if it existed. |
| `mentat.drop_edge_view(:attr)` | Drop the edge view. Returns true if it existed. |
| `mentat.create_property_graph_ddl(graph_name, vertex_attrs[], edge_attrs[])` | Generate the CREATE PROPERTY GRAPH text. Does NOT execute. Works on any PG version. |

## Caveats and design notes

1. **Edge SOURCE/DESTINATION resolution.** SQL/PGQ requires explicit
   SOURCE/DESTINATION references for edge tables. The DDL generator
   currently uses the **first** vertex attribute as both source and
   destination labels. For multi-vertex-type graphs (person ->
   company), you'll want to hand-edit the generated DDL or call
   `create_property_graph_ddl` per-edge with the right vertex-attr
   pair. A future revision will accept a per-edge `(src-attr,
   dst-attr)` mapping.

2. **Edge IDs are synthetic.** The edge view exposes `id = e * 100000
   + v` as a synthetic primary key. With realistic entity ids this
   won't collide, but for very large entity-id ranges you may want
   to redefine the view.

3. **Datom type fan-out.** Each vertex view reads a single typed
   current-state table (`mentat.current_text` / `current_long` /
   `current_ref` / etc.: the values entities have now; before 1.19.0
   these views read the log and also listed replaced and retracted
   values, and `ALTER EXTENSION pg_mentat UPDATE` makes them again), so a
   "person" with mixed-type attributes has one view per attribute.
   To get multiple property columns in one vertex view, materialize
   a custom view by hand (combining several datom tables on `e`)
   and reference that from the property graph.

4. **Read-only.** SQL/PGQ is a read-only graph view over base
   tables. Updates still go through `mentat.t`. The vertex and
   edge views automatically reflect new transactions because they
   are non-materialized views.

## What this does NOT (yet) give you

- **Native graph storage.** SQL/PGQ is a graph view over relational
  tables. For native graph workloads, integrate Apache AGE or Neo4j.
- **Graph patterns today.** Use Datalog: `[?p :person/employer ?c] [?c
  :company/name ?cn]` is the same hop.
- **Heterogeneous edge types.** All edges in the generated DDL share
  the same source and destination labels. Multi-typed graphs (e.g.
  `person -> company` and `person -> person`) need hand-edited DDL.

## See also

- ISO/IEC 9075-16:2023 (SQL/PGQ standard)
