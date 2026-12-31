#!/usr/bin/env python3
"""Random Datalog queries against pg_mentat, checked by a brute-force evaluator.

    fuzz_queries.py load                    make the data (a database with pg_mentat)
    fuzz_queries.py run <count> <seed>      run queries, shrink and print mismatches
    fuzz_queries.py cases <count> <seed>    print cases for src/fuzz_cases.json

Connects as libpq does (PGHOST, PGDATABASE, ...).  Needs psycopg 3.

A query is generated clause by clause, each using variables that the clauses
before it bind.  The evaluator takes the clauses in that order, one binding at
a time; the query's text has them shuffled.  A variable that an or-join,
not-join or rule keeps to itself often has the name of an outer one.
"""
import collections
import datetime
import json
import random
import sys

import psycopg

ATTRS = {
    "name": ("string", "one"), "tags": ("string", "many"), "age": ("long", "one"),
    "num": ("long", "many"), "score": ("double", "one"), "ok": ("boolean", "one"),
    "kw": ("keyword", "one"), "at": ("instant", "one"), "uid": ("uuid", "one"),
    "friend": ("ref", "many"), "boss": ("ref", "one"),
}
ENTITIES = [500001 + i for i in range(7)]
VALUES = {
    "string": ["ann", "5", "02134", "1e5", "true", "null", "NaN", ":k/x", "", "d1", "k/x"],
    "long": [1, 2, 3, 5, 10, -4],
    "double": [1.5, -2.5, 0.25, 5.0, 10.0],
    "boolean": [True, False],
    "keyword": [":k/x", ":k/y", ":true"],
    "instant": [1577836800000000, 1622505600500000, -1],
    "uuid": ["00000000-0000-0000-0000-00000000000%d" % i for i in (1, 2)],
    "ref": ENTITIES,
}
NUMBERS = ("long", "double")
TEXTS = ("string", "keyword")
R = random.Random()


def edn(value):
    """A (type, value) as EDN."""
    t, v = value
    if t in ("keyword", "long", "ref"):
        return str(v)
    if t == "string":
        return json.dumps(v)
    if t == "boolean":
        return "true" if v else "false"
    if t == "instant":
        at = datetime.datetime(1970, 1, 1) + datetime.timedelta(microseconds=v)
        return '#inst "%sZ"' % at.isoformat(timespec="microseconds")
    if t == "uuid":
        return '#uuid "%s"' % v
    return repr(v)


# --- Data -------------------------------------------------------------------

def transactions():
    """The same transactions every time: the schema, then nine of data."""
    rnd = random.Random(11)
    txs = [[("{:db/ident :z/%s :db/valueType :db.type/%s :db/cardinality :db.cardinality/%s}"
             % (a, t, c)) for a, (t, c) in ATTRS.items()]]
    live = {}
    for _ in range(9):
        ops, used = [], set()
        for _ in range(9):
            e, a = rnd.choice(ENTITIES), rnd.choice(list(ATTRS))
            if (e, a) in used:
                continue
            used.add((e, a))
            t, card = ATTRS[a]
            have = live.setdefault((e, a), [])
            if have and rnd.random() < 0.3:
                v = have.pop(rnd.randrange(len(have)))
                ops.append(":db/retract %d :z/%s %s" % (e, a, edn((t, v))))
            else:
                v = rnd.choice(VALUES[t])
                if card == "one":
                    have.clear()
                if v not in have:
                    have.append(v)
                ops.append(":db/add %d :z/%s %s" % (e, a, edn((t, v))))
        txs.append(["[%s]" % op for op in ops])
    return ["[%s]" % " ".join(tx) for tx in txs]


class Data:
    """Every datom of the store, by transaction."""

    TABLES = {
        "string": ("text", "v"), "long": ("long", "v"), "double": ("double", "v"),
        "boolean": ("boolean", "v"), "keyword": ("keyword", "':' || v"), "ref": ("ref", "v"),
        "uuid": ("uuid", "v::text"),
        "instant": ("instant", "(extract(epoch from date_trunc('second', v))::bigint * 1000000"
                    " + extract(microseconds from v)::bigint % 1000000)"),
        "bytes": ("bytes", "encode(v, 'hex')"),
    }

    def __init__(self, cur):
        cur.execute("SELECT entid, ident FROM mentat.schema")
        self.idents = dict(cur.fetchall())
        self.log = []
        for t, (table, v) in self.TABLES.items():
            cur.execute("SELECT e, a, %s, tx, added FROM mentat.datoms_%s_new" % (v, table))
            self.log += [(e, a, (t, v), tx, added) for e, a, v, tx, added in cur.fetchall()]
        self.log.sort(key=lambda d: (d[3], d[4]))
        self.attr = {i[3:]: e for e, i in self.idents.items() if i.startswith(":z/")}
        user = set(self.attr.values())
        self.txs = sorted({d[3] for d in self.log if d[1] in user})

    def view(self, opts):
        as_of, since = opts.get("asOf"), opts.get("since")
        live, log = {}, []
        for e, a, v, tx, added in self.log:
            if as_of is not None and tx > as_of:
                continue
            if since is None or tx > since:
                log.append((e, a, v, tx, added))
            if added:
                live.setdefault((e, a, v), tx)
            else:
                live.pop((e, a, v), None)
        rows = [(e, a, v, tx, True) for (e, a, v), tx in live.items()
                if since is None or tx > since]
        return rows, log


# --- Evaluator --------------------------------------------------------------

def unify(b, place, value):
    """`b` with `place` equal to `value`, or None.  A place is None for _, a
    variable's name, or a constant (type, value)."""
    if place is None:
        return b
    if not isinstance(place, str):
        return b if place == value else None
    if place in b:
        return b if b[place] == value else None
    return {**b, place: value}


def unify_all(b, places, values):
    for place, value in zip(places, values):
        b = unify(b, place, value)
        if b is None:
            return None
    return b


class Unsure(Exception):
    """The answer depends on what the compiler knows of a variable's type."""


def compare(op, x, y):
    (s, a), (t, b) = x, y
    if s in NUMBERS and t in NUMBERS:
        pass
    elif {s, t} in ({"ref", "long"}, {"ref", "double"}, {"instant", "long"}):
        # An entity id compares with a number if the variable is known to be a
        # ref, but the values of [?e ?a ?v] that are refs don't.  A plain JSON
        # number given for an instant is its microseconds.
        raise Unsure()
    elif s in TEXTS and t in TEXTS:
        a, b = (v[1:] if k == "keyword" else v for k, v in (x, y))
    elif s != t:
        return False
    return {"<": a < b, ">": a > b, "<=": a <= b, ">=": a >= b, "=": a == b, "!=": a != b}[op]


def arithmetic(op, x, y):
    (s, a), (t, b) = x, y
    if s == t == "long":
        if op == "/":
            q = abs(a) // abs(b)
            return ("long", q if (a < 0) == (b < 0) else -q)
        return ("long", {"+": a + b, "-": a - b, "*": a * b}[op])
    a, b = float(a), float(b)
    return ("double", {"+": a + b, "-": a - b, "*": a * b, "/": a / b if b else 0.0}[op])


class Evaluator:
    def __init__(self, data, query):
        self.data, self.query = data, query
        self.live, self.log = data.view(query["opts"])
        self.values = collections.defaultdict(list)
        for e, a, v, _, _ in self.live:
            self.values[e, a].append(v)
        self.rules = {name: set() for name in query["rules"]}
        while True:
            new = {name: {tuple(b[v] for v in head)
                          for head, body in clauses for b in self.body([{}], body)}
                   for name, clauses in query["rules"].items()}
            if new == self.rules:
                break
            self.rules = new

    def body(self, bindings, clauses):
        for clause in clauses:
            found = {}
            for b in bindings:
                for r in getattr(self, clause[0])(b, *clause[1:]):
                    found[frozenset(r.items())] = r
            bindings = list(found.values())
        return bindings

    def pattern(self, b, e, a, v, tx, added):
        history = added is not None or self.query["opts"].get("history")
        for d in self.log if history else self.live:
            places = (e, ("ref", self.data.attr[a[1]]) if isinstance(a, tuple) else a, v, tx, added)
            r = unify_all(b, places, (("ref", d[0]), ("ref", d[1]), d[2], ("ref", d[3]),
                                      ("boolean", d[4])))
            if r is not None:
                yield r

    def rows(self, b, places, rows, _how):
        for row in rows:
            r = unify_all(b, places, row)
            if r is not None:
                yield r

    def rule(self, b, name, args):
        yield from self.rows(b, args, self.rules[name], None)

    @staticmethod
    def get(b, x):
        return b[x] if isinstance(x, str) else x

    def predicate(self, b, op, x, y):
        if compare(op, self.get(b, x), self.get(b, y)):
            yield b

    def function(self, b, op, x, y, result):
        value = arithmetic(op, self.get(b, x), self.get(b, y))
        if result not in b:
            yield {**b, result: value}
        elif compare("=", b[result], value):
            if b[result][0] != value[0]:
                # 5 and 5.0 are equal here; the text's order decides which.
                raise Unsure()
            yield b

    def get_else(self, b, e, a, default, result):
        values = self.values[b[e][1], self.data.attr[a]]
        yield {**b, result: values[0] if values else default}

    def missing(self, b, e, a):
        if not self.values[b[e][1], self.data.attr[a]]:
            yield b

    def negation(self, b, listed, clauses):
        inner = b if listed is None else {v: b[v] for v in listed}
        if not self.body([inner], clauses):
            yield b

    def union(self, b, listed, arms):
        inner = b if listed is None else {v: b[v] for v in listed if v in b}
        for arm in arms:
            for r in self.body([inner], arm):
                yield {**b, **(r if listed is None else {v: r[v] for v in listed})}


# --- Text -------------------------------------------------------------------

def place(x):
    return "_" if x is None else x if isinstance(x, str) else edn(x)


def conjunction(clauses):
    clauses = [show(c) for c in clauses]
    R.shuffle(clauses)
    return " ".join(c for c in clauses if c)


def show(clause):
    kind, *c = clause
    if kind == "pattern":
        e, a, v, tx, added = c
        text = [place(e), ":z/" + a[1] if isinstance(a, tuple) else a, place(v)]
        if tx is not None or added is not None:
            text.append(place(tx))
        if added is not None:
            text.append(place(added))
        return "[%s]" % " ".join(text)
    if kind == "rows":
        places, rows, how = c
        if how == "in":
            return ""
        one = "[%s]" % " ".join(place(p) for p in places)
        if how == "scalar":
            return "[(ground %s) %s]" % (edn(rows[0][0]), places[0])
        if how == "coll":
            return "[(ground [%s]) [%s ...]]" % (" ".join(edn(r[0]) for r in rows), places[0])
        if how == "tuple":
            return "[(ground [%s]) %s]" % (" ".join(map(edn, rows[0])), one)
        rows = " ".join("[%s]" % " ".join(map(edn, r)) for r in rows)
        return "[(ground [%s]) [%s]]" % (rows, one)
    if kind == "rule":
        return "(%s %s)" % (c[0], " ".join(map(place, c[1])))
    if kind == "predicate":
        return "[(%s %s %s)]" % (c[0], place(c[1]), place(c[2]))
    if kind == "function":
        return "[(%s %s %s) %s]" % (c[0], place(c[1]), place(c[2]), c[3])
    if kind == "get_else":
        return "[(get-else $ %s :z/%s %s) %s]" % (c[0], c[1], edn(c[2]), c[3])
    if kind == "missing":
        return "[(missing? $ %s :z/%s)]" % tuple(c)
    listed, body = c
    head = "" if listed is None else "[%s] " % " ".join(sorted(listed))
    join = "" if listed is None else "-join"
    if kind == "negation":
        return "(not%s %s%s)" % (join, head, conjunction(body))
    arms = [show(a[0]) if len(a) == 1 and show(a[0]) else "(and %s)" % conjunction(a)
            for a in body]
    return "(or%s %s%s)" % (join, head, " ".join(arms))


def query_text(q):
    find = [("(%s %s)" % (q["agg"][0], v)) if q["agg"] and v == q["agg"][1] else v
            for v in q["find"]]
    text = ":find " + " ".join(find)
    if q["in"]:
        text += " :in " + " ".join(form for form, _ in q["in"])
    if q["with"]:
        text += " :with " + " ".join(q["with"])
    if q["rules"]:
        clauses = ["[(%s %s) %s]" % (name, " ".join(head), conjunction(body))
                   for name, cs in q["rules"].items() for head, body in cs]
        text += " :rules [%s]" % " ".join(clauses)
    text += " :where " + conjunction(q["where"])
    if q["order"]:
        text += " :order " + " ".join("(%s %s)" % o for o in q["order"])
    return "[%s]" % text


# --- Generator --------------------------------------------------------------

def const(t):
    return (t, R.choice(VALUES[t]))


class Scope:
    """The variables a clause list can use.  `types` has the type of each, or
    "any".  Names are fresh, except that a join's own variables may take the
    names in `outer`."""

    counter = 0

    def __init__(self, types=None, outer=(), rules=None, depth=0):
        self.types, self.outer = dict(types or {}), list(outer)
        self.rules, self.depth = rules or {}, depth

    def new(self, t):
        names = [v for v in self.outer if v not in self.types]
        if names and R.random() < 0.6:
            v = R.choice(names)
            self.outer.remove(v)
        else:
            Scope.counter += 1
            v = R.choice(["?v%d", "?x-%d", "?y+%d", "?%d", "?q*%d!"]) % Scope.counter
        self.types[v] = t
        return v

    def pick(self, *types):
        found = [v for v, t in self.types.items() if t in types]
        return R.choice(found) if found else None

    def pattern(self, bind=True, must=None):
        e = must or (self.pick("ref") if R.random() < 0.85 else None)
        if e is None:
            e = self.new("ref") if bind else None
        r = R.random()
        if r < 0.07 and bind:
            v = R.choice([None, "new", "const"])
            v = self.new("any") if v == "new" else const(R.choice(["long", "string", "keyword"])) \
                if v == "const" else None
            return ("pattern", e, self.new("attr"), v, None, None)
        a = R.choice(list(ATTRS))
        t = ATTRS[a][0]
        r = R.random()
        if r < 0.3:
            v = const(t)
        elif r < 0.4:
            v = None
        elif r < 0.6 and self.pick(t, "any"):
            v = self.pick(t, "any")
        else:
            v = self.new(t) if bind else None
        tx = added = None
        if R.random() < 0.06:
            tx = self.new("tx") if bind else None
            if R.random() < 0.5:
                added = self.new("boolean") if bind and R.random() < 0.5 else self.pick("boolean")
        return ("pattern", e, ("attr", a), v, tx, added)

    def predicate(self):
        x = self.pick("long", "double", "string", "keyword", "instant", "boolean", "uuid", "any")
        if x is None:
            return None
        t = self.types[x]
        op = R.choice(["<", ">", "<=", ">=", "=", "!="])
        if t in ("boolean", "uuid"):
            op = R.choice(["=", "!="])
        near = {"long": ["long", "double"], "double": ["long", "double"],
                "string": ["string", "keyword"], "keyword": ["string", "keyword"],
                "any": ["long", "double", "string", "keyword", "instant"]}.get(t, [t])
        if R.random() < 0.08:
            near = ["string", "long", "boolean"]
        s = R.choice(near)
        y = self.pick(*[n for n in near if n != "any"]) if R.random() < 0.4 else None
        pair = [x, y or const(s)]
        R.shuffle(pair)
        return ("predicate", op, pair[0], pair[1])

    def function(self):
        x = self.pick("long", "double")
        if x is None:
            return None
        y = self.pick("long", "double") if R.random() < 0.3 else const(R.choice(["long", "double"]))
        op = R.choice("+-*/")
        if op == "/" and isinstance(y, str):
            op = "+"
        pair = [x, y]
        if op != "/":
            R.shuffle(pair)
        double = "double" in (self.types[x], self.types[y] if isinstance(y, str) else y[0])
        bound = self.pick("long", "double") if R.random() < 0.15 else None
        result = bound or self.new("double" if double else "long")
        return ("function", op, pair[0], pair[1], result)

    def get_else(self):
        e = self.pick("ref")
        if e is None:
            return None
        a = R.choice([a for a, (_, c) in ATTRS.items() if c == "one"])
        t = ATTRS[a][0]
        d = const(t if t == "ref" or R.random() < 0.8 else R.choice(["long", "string"]))
        return ("get_else", e, a, d, self.new(t if d[0] == t else "any"))

    def ground(self):
        types = ["string", "long", "double", "boolean", "keyword", "instant", "uuid"]
        how = R.choice(["scalar", "coll", "tuple", "rel"])
        width = 1 if how in ("scalar", "coll") else R.randint(1, 2)
        count = 1 if how in ("scalar", "tuple") else R.randint(1, 3)
        places = []
        for _ in range(width):
            t = R.choice(types)
            v = self.pick(*types) if R.random() < 0.6 else None
            places.append(v if v and v not in places else self.new(t))
        rows = [[const(self.types[p]) for p in places] for _ in range(count)]
        return ("rows", places, rows, how)

    def inner(self, listed, more):
        types = self.types if listed is None else {v: self.types[v] for v in listed}
        outer = [] if listed is None else [v for v in self.types if v not in listed]
        return Scope({**types, **more}, outer, self.rules, self.depth + 1)

    def share(self):
        """Variables for a join's list, or None for a plain or / not."""
        if R.random() < 0.5:
            return None
        n = R.randint(1, max(1, len(self.types)))
        listed = set(R.sample(sorted(self.types), min(n, 3)))
        ref = self.pick("ref")
        return listed | ({ref} if ref else set())

    def negation(self):
        if not self.pick("ref"):
            return None
        listed = self.share()
        s = self.inner(listed, {})
        body = [s.pattern(R.random() < 0.5, s.pick("ref"))]
        body += s.extras(2)
        return ("negation", listed, body)

    def union(self):
        if not self.pick("ref"):
            return None
        listed = self.share()
        new, t = None, None
        if R.random() < 0.6:
            t = R.choice(["long", "string", "ref", "keyword", "double"])
            new = self.new(t)
            del self.types[new]
        arms, found = [], set()
        for _ in range(R.randint(1, 3)):
            s = self.inner(listed, {})
            s.outer = [v for v in s.outer if v != new]
            arm = []
            if new:
                u = t if R.random() < 0.8 else R.choice(["long", "double", "string"])
                found.add(u)
                a = R.choice([a for a, (x, _) in ATTRS.items() if x == u])
                s.types[new] = u
                arm.append(("pattern", s.pick("ref"), ("attr", a), new, None, None))
                if arm[0][1] == new:
                    arm[0] = ("pattern", None) + arm[0][2:]
            else:
                arm.append(s.pattern(R.random() < 0.4, s.pick("ref")))
            arm += s.extras(2)
            arms.append(arm)
        if new:
            self.types[new] = found.pop() if len(found) == 1 else "any"
            if listed is not None:
                listed = listed | {new}
        return ("union", listed, arms)

    def rule_call(self):
        if not self.rules:
            return None
        name = R.choice(list(self.rules))
        args = []
        for t in self.rules[name]:
            old = self.pick(t) if t != "any" else None
            if old and R.random() < 0.7:
                args.append(old)
            elif t != "any" and R.random() < 0.2:
                args.append(const(t))
            else:
                args.append(self.new(t))
        return ("rule", name, args)

    def extras(self, most):
        makers = [self.predicate] * 3 + [self.function] * 2 + [self.get_else] * 2
        makers += [self.ground, self.rule_call, self.pattern, self.missing]
        if self.depth < 3:
            makers += [self.negation] * 2 + [self.union] * 2
        made = [R.choice(makers)() for _ in range(R.randint(0, most))]
        return [m for m in made if m]

    def missing(self):
        e = self.pick("ref")
        return ("missing", e, R.choice(list(ATTRS))) if e else None


def make_rules():
    rules, types = {}, {}
    if R.random() < 0.5:
        return rules, types
    a = R.choice(["friend", "boss"])
    step = ("pattern", "?x", ("attr", a), "?y", None, None)
    if R.random() < 0.5:
        up = [("pattern", "?x", ("attr", a), "?z", None, None), ("rule", "reach", ["?z", "?y"])]
        s = Scope({"?x": "ref", "?y": "ref", "?z": "ref"}, ["?o", "?p"], depth=2)
        up += [c for c in s.extras(1) if c[0] not in ("negation", "union")]
        base = [step] + Scope({"?x": "ref", "?y": "ref"}, ["?z"], depth=1).extras(1)
        rules["reach"] = [(["?x", "?y"], base), (["?x", "?y"], up)]
        if R.random() < 0.3:
            back = [("pattern", "?y", ("attr", "boss"), "?w", None, None),
                    ("rule", "reach", ["?x", "?w"])]
            rules["reach"].append((["?x", "?y"], back))
        types["reach"] = ["ref", "ref"]
    if R.random() < 0.6:
        clauses, found = [], set()
        t = R.choice(["long", "string", "double", "keyword"])
        for _ in range(R.randint(1, 2)):
            u = t if R.random() < 0.7 else R.choice(["long", "double", "string"])
            found.add(u)
            b = R.choice([b for b, (x, _) in ATTRS.items() if x == u])
            s = Scope({"?x": "ref", "?y": u}, ["?z", "?o"], depth=1)
            clauses.append((["?x", "?y"],
                            [("pattern", "?x", ("attr", b), "?y", None, None)] + s.extras(2)))
        rules["select"] = clauses
        types["select"] = ["ref", found.pop() if len(found) == 1 else "any"]
    return rules, types


def given(scope):
    """:in bindings: (form, input) pairs and the rows they stand for."""
    ins, clauses = [], []
    for _ in range(R.choice([0, 0, 1, 1, 2])):
        how = R.choice(["scalar", "coll", "tuple", "rel"])
        types = [R.choice(["string", "long", "double", "boolean", "keyword", "instant", "uuid"])
                 for _ in range(1 if how in ("scalar", "coll") else R.randint(1, 2))]
        count = 1 if how in ("scalar", "tuple") else R.randint(0, 3)
        names = [scope.new(t) for t in types]
        rows = [[const(t) for t in types] for _ in range(count)]
        cells = [[as_input(v) for v in row] for row in rows]
        form, value = {
            "scalar": lambda: (names[0], cells[0][0]),
            "coll": lambda: ("[%s ...]" % names[0], [c[0] for c in cells]),
            "tuple": lambda: ("[%s]" % " ".join(names), cells[0]),
            "rel": lambda: ("[[%s]]" % " ".join(names), cells),
        }[how]()
        ins.append((form, value))
        clauses.append(("rows", names, rows, "in"))
    return ins, clauses


def as_input(value):
    t, v = value
    tag = {"instant": "inst", "uuid": "uuid", "double": "double", "keyword": "keyword",
           "string": "string"}.get(t)
    plain_ok = t not in ("instant", "uuid") and not (t == "string" and v.startswith(":"))
    if tag is None or (plain_ok and R.random() < 0.5):
        return v
    return {"_t": tag, "v": v}


def generate(data):
    Scope.counter = 0
    rules, types = make_rules()
    s = Scope(rules=types)
    ins, where = given(s)
    where += [s.pattern() for _ in range(R.randint(1, 3))]
    where += s.extras(4)
    opts = {}
    if R.random() < 0.3:
        for k in R.choice([["asOf"], ["since"], ["asOf", "since"]]):
            opts[k] = R.choice(data.txs)
    if R.random() < 0.08:
        opts["history"] = True
    usable = [v for v, t in s.types.items() if t != "attr"] or list(s.types)
    find = R.sample(usable, min(len(usable), R.randint(1, 3)))
    agg, with_, order = None, [], []
    if R.random() < 0.3:
        v = R.choice(find)
        names = ["count", "count-distinct"]
        if s.types[v] in ("long", "double"):
            names += ["sum", "min", "max", "avg"]
        elif s.types[v] in ("string", "keyword", "instant", "boolean", "uuid"):
            names += ["min", "max"]
        agg = (R.choice(names), v)
        rest = [v for v in usable if v not in find]
        with_ = R.sample(rest, 1) if rest and R.random() < 0.5 else []
    elif R.random() < 0.3:
        order = [(R.choice(["asc", "desc"]), v) for v in find if s.types[v] != "any"]
    used = {name for name in rules if mentions(where, name)}
    rules = {n: c for n, c in rules.items() if n in used}
    return dict(where=where, rules=rules, find=find, agg=agg, order=order, opts=opts,
                types=s.types, **{"in": ins, "with": with_})


def mentions(clause, name):
    if isinstance(clause, (list, tuple)):
        return any(mentions(c, name) for c in clause)
    return clause == name


# --- Checking ---------------------------------------------------------------

def shown(value):
    """A value as edn_q's "tagged" JSON shows it, made hashable."""
    t, v = value
    if t in ("instant", "uuid", "double", "bytes"):
        return (t, v)
    if t == "string" and v.startswith(":"):
        return ("string", v)
    return ("plain", type(v).__name__, v)


def seen(cell):
    if isinstance(cell, dict):
        t = {"inst": "instant"}.get(cell["_t"], cell["_t"])
        return (t, float(cell["v"]) if t == "double" else cell["v"])
    return ("plain", type(cell).__name__, cell)


def expected(data, q):
    rows = {tuple(b[v] for v in q["find"] + q["with"])
            for b in Evaluator(data, q).body([{}], q["where"])}
    n = len(q["find"])
    if not q["agg"]:
        return collections.Counter(tuple(map(shown, r)) for r in {r[:n] for r in rows})
    f, v = q["agg"]
    i = q["find"].index(v)
    groups = collections.defaultdict(list)
    for r in rows:
        groups[tuple(x for j, x in enumerate(r[:n]) if j != i)].append(r[i])
    if n == 1 and not groups and f.startswith("count"):
        groups[()] = []
    out = collections.Counter()
    for key, values in groups.items():
        numbers = [x for _, x in values]
        t = values[0][0] if values else None
        if f == "count":
            r = ("long", len(values))
        elif f == "count-distinct":
            r = ("long", len(set(values)))
        elif f == "avg":
            r = ("double", sum(numbers) / len(numbers))
        else:
            r = (t, {"sum": sum, "min": min, "max": max}[f](numbers))
        row = [shown(x) for x in key]
        row.insert(i, shown(r))
        out[tuple(row)] += 1
    return out


def close(rows):
    """Sums of doubles depend on the order they are added in."""
    return collections.Counter({tuple((c[0], round(c[1], 6)) if c[0] == "double" else c
                                      for c in row): n for row, n in rows.items()})


def order_is_right(q, rows):
    def key(row):
        out = []
        for direction, v in q["order"]:
            x = row[q["find"].index(v)][-1]
            if q["types"][v] == "keyword":
                x = x[1:]
            out.append((x, direction))
        return out

    for a, b in zip(rows, rows[1:]):
        for (x, d), (y, _) in zip(key(a), key(b)):
            if x != y:
                if (x > y) == (d == "asc"):
                    return False
                break
    return True


def ask(cur, text, q):
    opts = dict(q["opts"], tagged=True)
    if q["in"]:
        opts["inputs"] = [v for _, v in q["in"]]
    cur.execute("SELECT edn_q(%s, %s::jsonb)->'results'", (text, json.dumps(opts)))
    return [tuple(map(seen, row)) for row in cur.fetchone()[0]]


def check(cur, data, q):
    """None if the answer is right, else what is wrong."""
    want = expected(data, q)
    text = query_text(q)
    try:
        rows = ask(cur, text, q)
    except psycopg.Error as e:
        return ("error", str(e).split("\n")[0][:200], text)
    got = collections.Counter(rows)
    if close(got) != close(want):
        return ("answer", "extra %s missing %s" % (dict(list((got - want).items())[:3]),
                                                   dict(list((want - got).items())[:3])), text)
    if q["order"] and not order_is_right(q, rows):
        return ("order", str(rows[:6]), text)
    return None


def smaller(q):
    """Queries with one clause less somewhere."""
    def lists(clauses):
        for i, c in enumerate(clauses):
            yield clauses[:i] + clauses[i + 1:]
            if c[0] == "negation":
                for body in lists(c[2]):
                    if body:
                        yield clauses[:i] + [(c[0], c[1], body)] + clauses[i + 1:]
            if c[0] == "union":
                for j, arm in enumerate(c[2]):
                    others = c[2][:j] + c[2][j + 1:]
                    if others:
                        yield clauses[:i] + [(c[0], c[1], others)] + clauses[i + 1:]
                    for body in lists(arm):
                        if body:
                            arms = c[2][:j] + [body] + c[2][j + 1:]
                            yield clauses[:i] + [(c[0], c[1], arms)] + clauses[i + 1:]

    ins = [c for c in q["where"] if c[0] == "rows" and c[3] == "in"]
    rest = [c for c in q["where"] if c not in ins]
    for where in lists(rest):
        yield dict(q, where=ins + where)
    for v in q["find"]:
        if len(q["find"]) > 1 and not (q["agg"] and q["agg"][1] == v):
            yield dict(q, find=[x for x in q["find"] if x != v],
                       order=[o for o in q["order"] if o[1] != v])
    for k in q["opts"]:
        yield dict(q, opts={a: b for a, b in q["opts"].items() if a != k})
    if q["agg"]:
        yield dict(q, agg=None, **{"with": []})


def shrink(cur, data, q, kind):
    again = True
    while again:
        again = False
        for s in smaller(q):
            try:
                r = check(cur, data, s) if conjunction(s["where"]) else None
            except (KeyError, TypeError, Unsure):
                continue
            if r and r[0] == kind and "unbound" not in r[1]:
                q, again = s, True
                break
    return q


def run(cur, count, seed):
    data = Data(cur)
    R.seed(seed)
    bad, answered, unsure, slow = collections.Counter(), 0, 0, 0
    shapes = collections.Counter()
    for _ in range(count):
        q = generate(data)
        try:
            expected(data, q)
        except Unsure:
            unsure += 1
            continue
        shapes.update({c for c in ("negation", "union", "rule", "function", "get_else", "rows")
                       if mentions(q["where"], c)})
        problem = check(cur, data, q)
        if problem and "query-timeout" in problem[1]:
            slow += 1
            continue
        answered += not problem and bool(expected(data, q))
        if problem:
            bad[problem[0]] += 1
            if sum(bad.values()) <= 5:
                small = shrink(cur, data, q, problem[0])
                kind, what, text = check(cur, data, small) or problem
                print(kind, what, text, json.dumps(small["opts"]),
                      json.dumps([v for _, v in small["in"]]), sep="\n    ", flush=True)
    print("seed %d: %d queries, %d with rows, %d unsure, %d timed out, "
          "mismatches %s, shapes %s"
          % (seed, count, answered, unsure, slow, dict(bad), dict(shapes)))
    return sum(bad.values())


def cases(cur, count, seed):
    """Checked cases with an or or a not, with their answers: asOf and since are
    given as the number of a transaction."""
    data = Data(cur)
    R.seed(seed)
    out = []
    while len(out) < count:
        q = generate(data)
        nested = mentions(q["where"], "negation") or mentions(q["where"], "union")
        # Entity ids of transactions and attributes differ between databases, and
        # a sum of doubles depends on the order they are added in.
        if not nested or {"tx", "attr"} & set(q["types"].values()) or len(query_text(q)) > 350:
            continue
        if q["agg"] and q["agg"][0] in ("sum", "avg"):
            continue
        try:
            want = expected(data, q)
        except Unsure:
            continue
        if check(cur, data, q) or not 0 < sum(want.values()) <= 12:
            continue
        opts = {k: data.txs.index(v) if k != "history" else v for k, v in q["opts"].items()}
        if q["in"]:
            opts["inputs"] = [v for _, v in q["in"]]
        text = query_text(q)
        real = dict(opts, tagged=True, **q["opts"])
        cur.execute("SELECT edn_q(%s, %s::jsonb)->'results'", (text, json.dumps(real)))
        rows = cur.fetchone()[0]
        if collections.Counter(tuple(map(seen, r)) for r in rows) == want:
            out.append([text, opts, rows])
    lines = [json.dumps(c, separators=(",", ":")) for c in out]
    print('{"transactions":%s,\n"cases":[\n%s\n]}' % (json.dumps(transactions()), ",\n".join(lines)))


def main():
    conn = psycopg.connect("", autocommit=True)
    cur = conn.cursor()
    cur.execute("SET client_min_messages = error; SET mentat.query_timeout_ms = 20000")
    command, *args = sys.argv[1:] or ["help"]
    if command == "load":
        for tx in transactions():
            cur.execute("SELECT edn_t(%s)", (tx,))
    elif command == "run":
        sys.exit(1 if run(cur, int(args[0]), int(args[1])) else 0)
    elif command == "cases":
        cases(cur, int(args[0]), int(args[1]))
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
