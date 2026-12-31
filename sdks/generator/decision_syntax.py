"""Decisions found by syntax tree: the part of check_template_decisions.py that does not read spellings.

The line rules of check_template_decisions.py are lists of spellings, and a decision spelled another way passed them:
`x ?? DEFAULT_TURNS`, `def run(self, prompt, max_turns=20)`, `if o.MaxTurns == 0 { o.MaxTurns = 20 }`, `{ get; set; } = 20;`,
`map_or(20, ..)`, `min(max_turns, 50)`, a wait of `0.2 * 2 ** i`, `context.WithTimeout(ctx, 30*time.Second)`, `orTimeout(30, ..)`,
`CancelAfter(30000)`, `name.replace("-", "_").lower()` and a cache kept in an instance field. The rules below read the syntax tree
(tree-sitter, one grammar per SDK language) and ask what a construct IS, whatever it is called:

  DEFAULT  a value the SDK supplies for a member of the description (describe/api.json): a parameter default or a field or property
           initialiser of that member, a fallback (`??`, `||`, `or`, a fallback call, a null-test conditional, a `None` arm), or an
           assignment under a test that the member is unset. The value is a DECIDED one: a number other than zero, a text that is not
           empty, `true`, or a named constant. The absent marker of a language and the zero of a plain member decide nothing.
  POLICY   a limit or a length of time the SDK chooses: `min`/`max`/`clamp` against a number or a named constant, a wait, sleep,
           timeout or deadline call given a number, and a duration built from a number.
  REWRITE  a name or text the SDK respells: a case change, or a replacement of one literal text by another.
  CACHE    a result kept and reused: a callable that looks a key up in a field of its object and stores under a key in the same field,
           or that tests a field of its own (or a variable of its file), answers with it and fills it from a call, keyed or not.
  VALIDATE a rejection: an error raised where a value of the caller's (a parameter, a member of one, or a member of the callable's
           own object) is absent, empty or falsy, or is compared with a literal. Whatever raises it (the error catalogue's accessor
           included), Rust is what rejects.

A member is recognised by its name in any casing (`max_turns`, `maxTurns`, `MaxTurns`), never by the function or file it is in.
Needs the tree-sitter grammars of sdks/python's `dev` extra, like sdks/conformance/check_wrapper_only.py.
"""

from __future__ import annotations

import functools
import json
import re
from functools import cache
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
GRAMMAR = {"python": "python", "typescript": "typescript", "go": "go", "csharp": "csharp", "java": "java", "rust": "rust"}

NUMBERS = frozenset({"integer", "float", "number", "int_literal", "float_literal", "integer_literal", "real_literal", "decimal_integer_literal",
                     "hex_integer_literal", "octal_integer_literal", "binary_integer_literal", "decimal_floating_point_literal",
                     "hex_floating_point_literal", "imaginary_literal"})
STRINGS = frozenset({"string", "template_string", "interpreted_string_literal", "raw_string_literal", "string_literal", "verbatim_string_literal",
                     "interpolated_string_expression", "concatenated_string"})
WRAPPERS = frozenset({"parenthesized_expression", "literal_element", "argument", "expression_list", "expression_statement", "non_null_expression",
                      "as_expression", "type_cast_expression", "cast_expression", "await_expression", "reference_expression"})
NAMES = frozenset({"identifier", "property_identifier", "field_identifier", "type_identifier", "shorthand_property_identifier",
                   "shorthand_property_identifier_pattern", "attribute", "member_expression", "selector_expression", "field_access",
                   "field_expression", "member_access_expression", "scoped_identifier", "qualified_name", "generic_name"})
CALLS = frozenset({"call", "call_expression", "invocation_expression", "method_invocation"})
CALLABLES = frozenset({"function_definition", "lambda", "function_declaration", "method_definition", "arrow_function", "function_expression",
                       "generator_function_declaration", "generator_function", "method_declaration", "func_literal", "constructor_declaration",
                       "local_function_statement", "lambda_expression", "anonymous_method_expression", "accessor_declaration",
                       "compact_constructor_declaration", "function_item", "closure_expression"})
CLASSES = frozenset({"class_definition", "class_declaration", "class_body", "struct_declaration", "record_declaration", "interface_declaration",
                     "impl_item"})
ASSIGNMENTS = frozenset({"assignment", "assignment_expression", "assignment_statement", "augmented_assignment_expression", "augmented_assignment",
                         "compound_assignment_expr"})
CONDITIONALS = frozenset({"conditional_expression", "ternary_expression"})
IFS = frozenset({"if_statement", "if_expression"})

FALLBACK_CALL = re.compile(r"^(?:map_or|map_or_else|unwrap_or|unwrap_or_else|get_or_insert|get_or_insert_with|or_insert|or_insert_with|"
                           r"requireNonNullElse|requireNonNullElseGet|getOrDefault|orElse|orElseGet|GetValueOrDefault|setdefault|getattr|Or)$")
CLAMP_CALL = re.compile(r"(?i)^(?:min|max|clamp|coerceatleast|coerceatmost|saturating_(?:add|sub|mul))$")
WAIT_CALL = re.compile(r"(?i)^(?:(?:wait|await|sleep|delay|park)\w*|\w*(?:timeout|deadline)\w*|cancelafter|after|afterfunc|tick|newtimer|newticker)$")
DURATION_CALL = re.compile(r"(?i)^(?:(?:from|of|as)_?)?(?:nanos|micros|millis|secs|seconds|milliseconds|microseconds|nanoseconds|minutes|hours|days)"
                           r"(?:_?f(?:32|64))?$|^timedelta$|^duration$")
TIME_UNIT = re.compile(r"(?i)^(?:nano|micro|milli)?(?:second|sec)s?$|^(?:nanos|micros|millis|minutes?|hours?|days?)$")
GO_TIME_UNIT = re.compile(r"^time\.(?:Nanosecond|Microsecond|Millisecond|Second|Minute|Hour)$")
CASE_CALL = re.compile(r"^(?:lower|upper|title|capitalize|casefold|swapcase|toLowerCase|toUpperCase|toLocaleLowerCase|toLocaleUpperCase|"
                       r"ToLower|ToUpper|ToLowerInvariant|ToUpperInvariant|ToTitle|Title|to_lowercase|to_uppercase|to_ascii_lowercase|"
                       r"to_ascii_uppercase|make_ascii_lowercase|make_ascii_uppercase)$")
CONSTRUCTIONS = frozenset({"object_creation_expression", "new_expression", "implicit_object_creation_expression"})
NATIVE_ASK = re.compile(r"(?i)\bish_ffi|\bish_core::ffi|\bC\.ish_|\bnative\w*[.(\[]|union_?(?:variant|answer)")
KEYED_READ = re.compile(r"""\.get\(\s*["']\w+["']\s*\)$""")
ABSENT_CALL = re.compile(r"^(?:empty|getInstance|instance|absent|none|null)$")
FIELD_OF = re.compile(r"(?<![\w.])[A-Za-z_]\w*\.[A-Za-z_]\w*")
FINALIZED = re.compile(r"\b(?:runtime\.AddCleanup|runtime\.SetFinalizer|weakref\.finalize|(?i:\w*(?:cleaner|finalizer|finalization)\w*)\.(?:register|Register))\s*\(")
REPLACE_CALL = re.compile(r"^(?:replace|replaceAll|Replace|ReplaceAll|replacen|NewReplacer|translate)$")
LOOKUP_CALL = re.compile(r"^(?:get|has|containsKey|ContainsKey|TryGetValue|contains_key|contains|Load|get_mut)$")
STORE_CALL = re.compile(r"^(?:set|put|insert|Add|Store|putIfAbsent|TryAdd|setdefault|LoadOrStore|GetOrAdd|computeIfAbsent|entry)$")
NULL_TEST = re.compile(r"\b(?:None|null|undefined|nil)\b|\.is_none\(\)|\.is_some\(\)")
UNSET_TEST = (r"(?:===?|<=?|\bis\b) ?(?:0(?:\.0)?\b|None\b|null\b|undefined\b|nil\b|\"\"|'')", r"\.(?:is_none|is_empty|isEmpty|isBlank)\(\)",
              r"\bIsNullOr(?:Empty|WhiteSpace)\(", r"\blen\(")
SCREAMING = re.compile(r"^[A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+$|^[A-Z][A-Z0-9]{2,}$")
SELF_NAMES = frozenset({"self", "this"})


def same(a, b) -> bool:
    """Whether two nodes are one place in the text (the binding hands out a new object for every read of a node)."""
    return a is not None and b is not None and (a.start_byte, a.end_byte, a.type) == (b.start_byte, b.end_byte, b.type)


def squeeze(text: str) -> str:
    """A text with no blank around punctuation and one blank between words, so two spellings of one expression compare equal."""
    return re.sub(r"\s+", " ", re.sub(r"\s*([^\w\s])\s*", r"\1", text)).strip()


def text_of(node) -> str:
    return node.text.decode("utf-8", errors="replace")


def canon(name: str) -> str:
    """A name without its casing: `max_turns`, `maxTurns` and `MaxTurns` are one member."""
    return re.sub(r"[^a-z0-9]", "", name.lower())


@cache
def api_members(root: Path = ROOT) -> frozenset[str]:
    """Every member of the description, without casing: the fields of its types, the members of its classes and the parameters and
    options of their methods."""
    api = json.loads((root / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
    names: set[str] = set()

    def take(entry) -> None:
        if isinstance(entry, dict):
            for key in ("name", "key"):
                if isinstance(entry.get(key), str):
                    names.add(canon(entry[key]))
        elif isinstance(entry, str):
            names.add(canon(entry))

    for described in api["types"].values():
        for field in described.get("fields", []):
            take(field)
    for described in api["classes"].values():
        for member in described.get("members", []):
            take(member)
        for method in described.get("methods", []):
            for parameter in method.get("params", []):
                take(parameter)
            options = method.get("options")
            for member in (options.get("members", []) if isinstance(options, dict) else []):
                take(member)
    names.discard("")
    return frozenset(names)


@cache
def api_classes(root: Path = ROOT) -> frozenset[str]:
    """Every class and type of the description, without casing."""
    api = json.loads((root / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
    return frozenset(canon(name) for name in (*api["types"], *api["classes"]))


@cache
def parser(lang: str):
    from tree_sitter_language_pack import get_parser

    return get_parser(GRAMMAR[lang])


def unwrap(node):
    """The expression inside parentheses, casts, argument and list wrappers, and a leading sign."""
    while node is not None:
        named = node.named_children
        if node.type in WRAPPERS and named:
            node = named[0] if node.type not in ("as_expression", "type_cast_expression", "cast_expression") else (node.child_by_field_name("value") or named[-1 if node.type == "cast_expression" else 0])
        elif node.type in ("unary_expression", "unary_operator", "prefix_unary_expression") and named and text_of(node)[:1] in "-+":
            node = named[-1]
        else:
            return node
    return node


def nonzero_number(node) -> bool:
    node = unwrap(node)
    if node is None or node.type not in NUMBERS:
        return False
    digits = re.match(r"(?:0[xX][0-9a-fA-F_]+|0[bB][01_]+|0[oO][0-7_]+|[0-9][0-9_]*(?:\.[0-9_]*)?(?:[eE][+-]?[0-9]+)?|\.[0-9_]+)", text_of(node))
    return bool(digits) and bool(re.search(r"[1-9a-fA-F]", re.sub(r"^0[xXbBoO]|[eE][+-]?[0-9]+$", "", digits.group(0))))


UNIT_FACTORS = frozenset({1e3, 1e6, 1e9, 1e-3, 1e-6, 1e-9})


def unit_factor(node) -> bool:
    """A power of a thousand that multiplies or divides a value that is no literal: `answer["milliseconds"] / 1000` changes the unit
    of what Rust answered; it chooses no length of time. (`0.2 * 2 ** i` is two literals: a length.)"""
    if node.type not in NUMBERS:
        return False
    try:
        value = float(text_of(node).replace("_", "").rstrip("fFdDlLuU"))
    except ValueError:
        return False
    parent = node.parent
    while parent is not None and parent.type in WRAPPERS:
        parent = parent.parent
    if value not in UNIT_FACTORS or parent is None or parent.type not in ("binary_expression", "binary_operator") or operator_of(parent) not in ("*", "/"):
        return False
    return not any(d.type in NUMBERS and not same(d, node) for d in descendants(parent))


def filled_string(node) -> bool:
    node = unwrap(node)
    if node is None or node.type not in STRINGS:
        return False
    body = re.sub(r"""^[A-Za-z@$#]*(?:\"{3}|'{3}|\"|'|`)|(?:\"{3}|'{3}|\"|'|`)#*$""", "", text_of(node))
    return bool(body)


def is_true(node) -> bool:
    node = unwrap(node)
    return node is not None and (node.type == "true" or (node.type == "boolean_literal" and text_of(node) == "true"))


def last_name(node) -> str:
    """The last name of a name expression (`o.maxTurns` -> `maxTurns`, `Defaults::TURNS` -> `TURNS`), "" for anything else."""
    node = unwrap(node)
    if node is None or node.type not in NAMES:
        return ""
    found = re.search(r"([A-Za-z_]\w*)\s*[?!]?\s*$", text_of(node))
    return found.group(1) if found else ""


class Source:
    """One parsed source text and what its declarations bind."""

    def __init__(self, lang: str, text: str, root: Path = ROOT) -> None:
        self.lang = lang
        self.lines = text.splitlines()
        self.tree = parser(lang).parse(text.encode("utf-8"))
        self.members = api_members(root)
        self.classes = api_classes(root)
        self.bound = self._constants()

    def holds_decided(self, value) -> bool:
        """Whether a constant's initialiser holds a decided literal anywhere (`20`, `Object.freeze({turns: 20})`); an empty or zero one does not."""
        return value.type not in CALLABLES and any(nonzero_number(d) or filled_string(d) or is_true(d) for d in descendants(value, stop=CALLABLES))

    def _constants(self) -> dict[str, bool]:
        """name -> whether it holds a decided value, for every constant this text declares (`const defaultTurns = 20`,
        `static final int LIMIT = 50`, a Python module-level name)."""
        found: dict[str, bool] = {}
        stack = [self.tree.root_node]
        while stack:
            node = stack.pop()
            kind = node.type
            if kind in CALLABLES:
                continue  # a local is not a constant of the file
            if kind in ("const_spec", "var_spec"):  # Go
                names = [c for c in node.named_children if c.type == "identifier"]
                value = node.child_by_field_name("value")
                values = value.named_children if value is not None else []
                found.update({text_of(n): self.holds_decided(v) for n, v in zip(names, values)})
            elif kind in ("const_item", "static_item"):  # Rust
                name, value = node.child_by_field_name("name"), node.child_by_field_name("value")
                if name is not None and value is not None:
                    found[text_of(name)] = self.holds_decided(value)
            elif kind == "variable_declarator":  # TypeScript module constants, C# and Java constant fields
                declaration = node.parent.parent if node.parent is not None and node.parent.type == "variable_declaration" else node.parent
                head = text_of(declaration).split("=", 1)[0] if declaration is not None else ""
                constant = (self.lang == "typescript" and re.match(r"\s*(?:export\s+)?const\b", head)) or \
                           (self.lang == "csharp" and re.search(r"\bconst\b|\bstatic\s+readonly\b|\breadonly\s+static\b", head)) or \
                           (self.lang == "java" and re.search(r"\bstatic\b", head) and re.search(r"\bfinal\b", head))
                name, value = node.child_by_field_name("name") or (node.named_children[0] if node.named_children else None), self.initialiser(node)
                if constant and name is not None and value is not None:
                    found[text_of(name)] = self.holds_decided(value)
            elif kind == "assignment" and self.lang == "python" and self.enclosing(node, CALLABLES | CLASSES) is None:
                left, right = node.child_by_field_name("left"), node.child_by_field_name("right")
                if left is not None and right is not None and left.type == "identifier":
                    found[text_of(left)] = self.holds_decided(right)
            stack.extend(node.children)
        return found

    @staticmethod
    def initialiser(node):
        """The expression after the `=` of a declarator, parameter or property, if it has one."""
        value = node.child_by_field_name("value") or node.child_by_field_name("right")
        if value is not None:
            return value
        after = False
        for child in node.children:
            if after and child.is_named:
                return child.named_children[0] if child.type == "equals_value_clause" and child.named_children else child
            after = after or child.type == "="
            if child.type == "equals_value_clause" and child.named_children:
                return child.named_children[0]
        return None

    @staticmethod
    def enclosing(node, kinds):
        holder = node.parent
        while holder is not None and holder.type not in kinds:
            holder = holder.parent
        return holder

    def named_constant(self, node) -> bool:
        """Whether the expression names a constant that holds a decided value. A name this text declares answers by its initialiser; a
        name declared elsewhere answers by its spelling (`DEFAULT_TURNS`, `defaultTurns`, `Defaults.Turns`). A member of the description
        is the caller's value whatever it is called, and the empty text of a language (`string.Empty`) decides nothing."""
        node = unwrap(node)
        if node is None or node.type not in NAMES:
            return False
        parts = re.findall(r"[A-Za-z_]\w*", re.sub(r"<[^<>]*>", "", text_of(node)))
        if not parts or parts[-1] in ("None", "True", "False", "NULL", "NaN", "Empty", "EMPTY", "MIN", "MAX", "MIN_VALUE", "MAX_VALUE"):
            return False
        name = parts[-1]
        if len(parts) == 1 or parts[0] in SELF_NAMES | {"Self"}:
            if name in self.bound:
                return self.bound[name]
        if canon(name) in self.members and not SCREAMING.match(name):
            return False
        return any(SCREAMING.match(part) or (canon(part).startswith("default") and len(canon(part)) > len("default")) for part in parts[-2:])

    def member_of(self, operand: str) -> str:
        """The member of the description an operand reads (`o.maxTurns`, `getMaxTurns()`, `o["max_turns"]`, `self.max_turns`), else ""."""
        keyed = re.search(r"""(?:\[\s*["'](\w+)["']\s*\]|\.get\(\s*["'](\w+)["']\s*\))$""", operand)
        if keyed:
            name = keyed.group(1) or keyed.group(2)
        else:
            operand = re.sub(r"(?:\.(?:Value|unwrap\(\)|get\(\))|[!?])+$", "", operand.lstrip("*&"))
            found = re.search(r"(\w+)(\(\))?$", operand)
            name = found.group(1) if found else ""
            if found and found.group(2):
                name = re.sub(r"^get_?(?=\w)", "", name)
        return name if self.is_member(name) else ""

    def unset_branches(self, condition) -> dict[str, str]:
        """branch ("then" / "else") -> the member that is unset when that branch runs."""
        tested = squeeze(text_of(condition)) if condition is not None else ""
        out: dict[str, str] = {}
        for operand, branch in unset_operands(tested):
            member = self.member_of(operand)
            if member:
                out.setdefault(branch, member)
        return out

    def chosen(self, branch) -> list:
        """(node, what) for every value a branch that runs for an unset member chooses: returned, assigned to a member, set by a setter,
        a `with` or a `put`, or the branch's own value."""
        out = []
        for node in descendants(branch, stop=CALLABLES | IFS):
            if node.type in RETURNS:
                value = node.named_children[0] if node.named_children else None
                if value is not None and (self.decided(value, truth=False) or self.computed(value)):
                    out.append((node, "a value returned where a member is unset"))
            elif node.type in ASSIGNMENTS and operator_of(node) in ("=", ""):
                left, right = sides(node)
                if left is not None and right is not None and self.member_of(squeeze(text_of(left))) and (
                        self.decided(right) or not self.static_slot(squeeze(text_of(left))) and self.computed(right)):
                    out.append((node, "a value assigned where a member is unset"))
            elif node.type in CALLS and self.sets_member(node):
                out.append((node, "a value set where a member is unset"))
        value = branch
        while value is not None and value.type in ("else_clause", "block", "expression_statement") and value.named_children:
            value = value.named_children[-1]
        if value is not None and self.decided(value, truth=False) and not renders_input(value):
            out.append((value, "a value chosen when a member is absent"))
        return out

    def sets_member(self, call) -> bool:
        name, _ = callee(self.lang, call)
        given = arguments(call)
        setter = re.match(r"(?:set|with|Set|With)_?([A-Za-z]\w*)$", name)
        if setter and len(given) == 1 and given[0] is not None:
            return self.is_member(setter.group(1)) and self.decided(given[0])
        if re.match(r"(?:put|set|add|insert|Add|Set|Put)$", name) and len(given) == 2 and given[0] is not None and given[1] is not None:
            key = re.fullmatch(r"""["'](\w+)["'](?:\.\w+\(\))?""", text_of(given[0]))
            return bool(key) and self.is_member(key.group(1)) and self.decided(given[1])
        return False

    def decided(self, node, constants: bool = True, truth: bool = True) -> bool:
        """Whether the expression is a value the SDK decides: a number other than zero, a text that is not empty, `true`, a named constant;
        looked at through one-argument wrappers."""
        node = handed_on(self.lang, node)
        return nonzero_number(node) or filled_string(node) or (truth and is_true(node)) or (constants and self.named_constant(node))

    def static_slot(self, name: str) -> bool:
        """Whether `name` is a `static` field of this text: a resource of the process (a native function table made at the first call),
        which holds no member of a value, whatever it is called."""
        return bool(re.fullmatch(r"\w+", name)) and any(re.search(rf"\bstatic\b[^=(;{{}}]*\s{name}\s*[;=]", line) for line in self.lines)

    def fills_its_own_property(self, node, target) -> bool:
        """Whether `target` is the backing field of the property the assignment stands in (`Details => _details ??= Decode()`): a value
        converted once for the property that answers it, not a fallback for a member the caller left out (CACHE reads what is kept)."""
        holder = node.parent
        while holder is not None and holder.type != "property_declaration":
            holder = holder.parent
        name = holder.child_by_field_name("name") if holder is not None else None
        return name is not None and canon(last_name(target)) == canon(text_of(name))

    def computed(self, node) -> bool:
        """Whether the expression is a value the SDK makes by a call: in a fallback for a member it is the SDK's choice, however the
        call is named. Not one: the absent marker a call spells (`Optional.empty()`, `NullNode.getInstance()`), what Rust's answer
        holds (a call of native code, a keyed read, a getter of another object) and an error (VALIDATE reads that)."""
        node = handed_on(self.lang, node)
        if node is None or node.type not in CALLS | CONSTRUCTIONS:
            return False
        whole = text_of(node)
        if NATIVE_ASK.search(whole) or KEYED_READ.search(whole) or raises(self.lang, node):
            return False
        if node.type in CONSTRUCTIONS:
            return True
        name, called = callee(self.lang, node)
        given = [a for a in arguments(node) if a is not None]
        if ABSENT_CALL.match(name) and not given:
            return False
        owner = re.split(r"[^\w]+$", called[: -len(name)])[0] if name else ""
        # a no-argument method of another object reads that object (`answer.turns()`, `value.Elem()`); a type's own function makes a value
        getter = bool(owner) and not given and owner.split(".")[0] not in SELF_NAMES and not owner.split(".")[-1][:1].isupper()
        return not getter and all(a.type in NUMBERS | STRINGS | {"true", "false", "boolean_literal"} for a in given)

    def read_member(self, node) -> str:
        """The member a fallback's left side reads: a name, a field, an element or a getter of an object; a function's answer is none."""
        node = unwrap(node)
        if node is None or node.type in CALLS and not re.search(r"[.:]", callee(self.lang, node)[1]):
            return ""
        return self.member_of(squeeze(text_of(node)))

    def is_member(self, name: str) -> bool:
        return bool(name) and canon(name) in self.members

    def line(self, node) -> int:
        return node.start_point[0] + 1

    def code(self, node) -> str:
        row = node.start_point[0]
        return self.lines[row].strip() if row < len(self.lines) else ""


def callee(lang: str, call) -> tuple[str, str]:
    """(last name, whole text) of what a call calls."""
    if lang == "java":
        name, target = call.child_by_field_name("name"), call.child_by_field_name("object")
        last = text_of(name) if name is not None else ""
        return last, (text_of(target) + "." if target is not None else "") + last
    function = call.child_by_field_name("function") or (call.named_children[0] if call.named_children else None)
    if function is None:
        return "", ""
    whole = re.sub(r"::<[^()]*>$|<[^()]*>$", "", text_of(function))
    found = re.search(r"([A-Za-z_]\w*)\s*$", whole)
    return (found.group(1) if found else ""), whole


def arguments(call) -> list:
    """The argument expressions of a call (a keyword argument is its value)."""
    holder = call.child_by_field_name("arguments")
    if holder is None:
        holder = next((c for c in call.named_children if c.type in ("argument_list", "arguments")), None)
    out = []
    for child in (holder.named_children if holder is not None else []):
        if child.type == "keyword_argument":
            child = child.child_by_field_name("value") or child
        out.append(unwrap(child))
    return out


# calls that only hand their one argument on (`Some(20)`, `Ptr(20)`, `Optional.of(20)`), and the no-argument conversions of a literal
WRAPPING_CALL = re.compile(r"^(?:Some|Ok|Ptr|ptr|PtrTo|of|Of|ofNullable|valueOf|from|boxed|Box)$")
CONVERSION_CALL = re.compile(r"^(?:into|to_string|to_owned)$")


def handed_on(lang: str, node):
    """The expression a value stands for, looked at through one-argument wrappers and address-of."""
    while node is not None:
        node = unwrap(node)
        if node is None:
            return node
        if node.type == "unary_expression" and text_of(node).startswith("&") and node.named_children:
            node = node.named_children[-1]
        elif node.type in CALLS:
            name, _ = callee(lang, node)
            given = arguments(node)
            function = node.child_by_field_name("function")
            if WRAPPING_CALL.match(name) and len(given) == 1:
                node = given[0]
            elif CONVERSION_CALL.match(name) and not given and function is not None and function.type == "field_expression":
                node = function.child_by_field_name("value")
            else:
                return node
        else:
            return node
    return node


# one operand of a condition: a name, a field, an element or a getter's answer
CHAIN = r"""[*&]?[A-Za-z_]\w*(?:(?:\?\.|\.|::|->)\w+(?:\(\))?|\[[^\[\]]*\]|\.get\(\s*["']\w+["']\s*\)|!(?!=)|\?(?!\.))*"""
ABSENT = r"""(?:None|null|undefined|nil|0(?:\.0)?|""|'')"""
# (pattern of one atom of a condition, the branch that runs when the operand it names is unset)
UNSET_ATOMS = (
    (rf"(?P<x>{CHAIN})\s*(?:===?|\bis\b(?!\s+not\b))\s*{ABSENT}", "then"),
    (rf"{ABSENT}\s*===?\s*(?P<x>{CHAIN})", "then"),
    (rf"(?P<x>{CHAIN})\s*(?:!==?|\bis\s+not\b)\s*{ABSENT}", "else"),
    (rf"{ABSENT}\s*!==?\s*(?P<x>{CHAIN})", "else"),
    (rf"(?P<x>{CHAIN})\.(?:is_none|is_empty|isEmpty|isBlank)\(\)", "then"),
    (rf"(?P<x>{CHAIN})\.(?:is_some\(\)|HasValue|isPresent\(\))", "else"),
    (rf"(?:\w+\.)?IsNullOr(?:Empty|WhiteSpace)\((?P<x>{CHAIN})\)", "then"),
    (rf"""["'](?P<key>\w+)["']\s*not\s+in\b.*""", "then"),
    (rf"""["'](?P<key>\w+)["']\s*in\b.*""", "else"),
    (rf"""{CHAIN}\.(?:has|containsKey|ContainsKey|contains_key|hasOwnProperty|TryGetValue|TryGetProperty)\(\s*["'](?P<key>\w+)["'].*\)""", "else"),
    (rf"(?P<x>{CHAIN})", "else"),
)


def split_condition(text: str) -> list[str]:
    """The operands of the `or` / `and` chain of a condition, outside any parentheses."""
    parts, depth, start, i = [], 0, 0, 0
    while i < len(text):
        c = text[i]
        depth += c in "([{"
        depth -= c in ")]}"
        joined = re.match(r"\|\||&&|(?<=\W)(?:or|and)(?=\W)", text[i:]) if depth == 0 and i else None
        if joined:
            parts.append(text[start:i])
            i += len(joined.group(0))
            start = i
        else:
            i += 1
    parts.append(text[start:])
    return [p.strip() for p in parts if p.strip()]


def unset_operands(condition: str) -> list[tuple[str, str]]:
    """(operand, branch) for every operand the condition tests for being unset: the branch is the one that runs when it is."""
    out = []
    for atom in split_condition(condition):
        flipped = False
        while True:
            negated = re.match(r"(?:!(?!=)|not\b)\s*(.*)$", atom, re.S)
            grouped = atom.startswith("(") and atom.endswith(")")
            if negated:
                atom, flipped = negated.group(1).strip(), not flipped
            elif grouped:
                atom = atom[1:-1].strip()
            else:
                break
        inner = split_condition(atom)
        if len(inner) > 1:
            found = unset_operands(atom)
        else:
            found = []
            for pattern, branch in UNSET_ATOMS:
                matched = re.fullmatch(pattern, atom, re.S)
                if matched:
                    named = matched.groupdict()
                    found = [(named.get("x") or "." + named["key"], branch)]
                    break
        out.extend((operand, {"then": "else", "else": "then"}[branch] if flipped else branch) for operand, branch in found)
    return out


@cache
def catalogue_words(root: Path) -> frozenset:
    """The codes and messages of the error catalogue: an SDK that writes one refers to Rust's text (ERR-CODE and ERR-TEXT judge
    where), it chooses no value."""
    words: set = set()
    try:
        codes = json.loads((root / "crates/ish-core/schemas/error-codes.json").read_text(encoding="utf-8"))
        words |= set(codes.get("codes", {})) | set(codes.get("host_codes", {}))
        host = json.loads((root / "sdks/generator/describe/api.json").read_text(encoding="utf-8")).get("errors", {}).get("host", {})
    except (OSError, ValueError):
        return frozenset(words)
    for name, entry in host.items():
        words.add(name)
        if isinstance(entry, dict):
            words |= {entry[k] for k in ("code", "message") if k in entry}
    return frozenset(words)


def renders_input(node) -> bool:
    """Whether the expression writes out what it was given: a text with interpolations, or the absent marker of JSON itself."""
    return text_of(node).strip("\"'`") == "null" or any(d.type in ("interpolation", "template_substitution") for d in descendants(node, stop=CALLABLES))


def descendants(node, stop=frozenset()):
    stack = [node]
    while stack:
        current = stack.pop()
        yield current
        stack.extend(c for c in current.children if c.type not in stop) if stop else stack.extend(current.children)


def closure_value(node):
    """The expression a closure or lambda answers with, when it is a single expression."""
    if node is None or node.type not in ("closure_expression", "lambda", "arrow_function", "lambda_expression"):
        return node
    body = node.child_by_field_name("body") or (node.named_children[-1] if node.named_children else None)
    return unwrap(body) if body is not None else None


def sides(node) -> tuple:
    """(target, value) of an assignment node of any of the six grammars."""
    left = node.child_by_field_name("left")
    right = node.child_by_field_name("right")
    named = node.named_children
    if left is None and named:
        left = named[0]
    if right is None and len(named) > 1:
        right = named[-1]
    return unwrap(left), unwrap(right)


def operator_of(node) -> str:
    operator = node.child_by_field_name("operator")
    if operator is not None:
        return text_of(operator)
    for child in node.children:
        if not child.is_named and child.type in ("??", "||", "or", "??=", "||=", "=", "*", "/", "&&", "and"):
            return child.type
    return ""


ANONYMOUS = frozenset({"lambda", "arrow_function", "closure_expression", "lambda_expression", "func_literal", "anonymous_method_expression"})
BINDINGS = ASSIGNMENTS | {"variable_declarator", "short_var_declaration", "let_declaration", "let_condition", "var_spec", "named_expression"}
STATEMENTS = frozenset({"block", "statement_list", "statement_block", "declaration_list", "class_body", "module", "program", "source_file"})
RETURNS = frozenset({"return_statement", "return_expression"})
NOT_A_BINDING = frozenset({"Some", "Ok", "Err", "var", "let", "mut", "const", "final", "ref", "out"})


def field_of_receiver(text: str, receiver: set[str]) -> str:
    """`self.table` when the expression is a field of the callable's own object, else ""."""
    owner = re.sub(r"\s+", "", text)
    return owner if "." in owner and "(" not in owner and "[" not in owner and owner.split(".")[0] in receiver else ""


def tests_lookup(test, owner: str, names: set[str]) -> bool:
    """Whether the condition of an `if` reads the field `owner` or a name bound from a lookup in it."""
    consequence = test.child_by_field_name("consequence") or test.child_by_field_name("body")
    head = text_of(test)[: (consequence.start_byte - test.start_byte) if consequence is not None else None]
    return owner in re.sub(r"\s+", "", head) or any(re.search(rf"(?<![\w.]){re.escape(n)}(?!\w)", head) for n in names)


def cache_stores(lang: str, function) -> list[tuple[str, object]]:
    """(field, store) for every keyed store into a field of the callable's own object that is made when a lookup in the same field missed:
    the store stands under a test of that lookup (or of a name bound from it), or after such a test returned the hit. A table that is
    only filled here and read elsewhere, or filled on another condition (what Rust answered), is not a cache."""
    body = function.child_by_field_name("body")
    if body is None:
        return []
    receiver = set(SELF_NAMES)
    holder = function.child_by_field_name("receiver")
    if holder is not None:
        receiver.update(re.findall(r"\(\s*([A-Za-z_]\w*)\s", text_of(holder)))
    looked: dict[str, list] = {}
    stored: dict[str, list] = {}
    tests = []
    for inner in descendants(body):
        if inner.type in IFS:
            tests.append(inner)
        if inner.type in CALLS:
            name, whole = callee(lang, inner)
            owner = field_of_receiver(whole[: -len(name)].rstrip(".?!: "), receiver) if name and whole.endswith(name) else ""
            if owner and LOOKUP_CALL.match(name):
                looked.setdefault(owner, []).append(inner)
            if owner and STORE_CALL.match(name) and len(arguments(inner)) >= (1 if name == "entry" else 2):
                stored.setdefault(owner, []).append(inner)
        elif inner.type in ("subscript", "subscript_expression", "index_expression", "element_access_expression"):
            owner = field_of_receiver(text_of(inner.named_children[0]), receiver) if inner.named_children else ""
            if owner:
                parent = inner.parent
                while parent is not None and parent.type in WRAPPERS:
                    parent = parent.parent
                target = unwrap(sides(parent)[0]) if parent is not None and parent.type in ASSIGNMENTS else None
                written = target is not None and (target.start_byte, target.end_byte) == (inner.start_byte, inner.end_byte)
                (stored if written else looked).setdefault(owner, []).append(inner)
        elif inner.type in ("comparison_operator", "binary_expression") and lang in ("python", "typescript") and re.search(r"\bin\b", text_of(inner)):
            owner = field_of_receiver(text_of(inner.named_children[-1]), receiver) if inner.named_children else ""
            if owner:
                looked.setdefault(owner, []).append(inner)
    out = []
    for owner in sorted(set(looked) & set(stored)):
        names: set[str] = set()
        for lookup in looked[owner]:
            binding = lookup.parent
            while binding is not None and binding.type not in BINDINGS and binding.type not in STATEMENTS and binding is not function:
                binding = binding.parent
            if binding is not None and binding.type in BINDINGS and binding.named_children:
                names.update(set(re.findall(r"[A-Za-z_]\w*", text_of(binding).split("=", 1)[0])) - NOT_A_BINDING - receiver)

        about = [t for t in tests if tests_lookup(t, owner, names)]
        for store in stored[owner]:
            under = any(t.start_byte <= store.start_byte and store.end_byte <= t.end_byte for t in about)
            after = any(t.end_byte <= store.start_byte and any(d.type in RETURNS for d in descendants(t, stop=CALLABLES)) for t in about)
            if under or after:
                out.append((owner, store))
                break
    return out



def file_variables(source: "Source") -> set[str]:
    """The variables a file declares outside every callable and class (TypeScript `let`, Go `var`, a Python module name)."""
    found: set[str] = set()
    stack = [source.tree.root_node]
    while stack:
        node = stack.pop()
        if node.type in CALLABLES or node.type in CLASSES:
            continue
        if node.type in ("lexical_declaration", "variable_declaration") and source.lang == "typescript" and not text_of(node).startswith("const"):
            found.update(text_of(c.child_by_field_name("name")) for c in node.named_children if c.type == "variable_declarator")
        elif node.type == "var_spec":
            found.update(text_of(c) for c in node.named_children if c.type == "identifier")
        elif node.type == "assignment" and source.lang == "python" and node.named_children and node.named_children[0].type == "identifier":
            found.add(text_of(node.named_children[0]))
        stack.extend(node.children)
    return found


def class_fields(function) -> set[str]:
    """The fields the class around a Java or C# callable declares: they are read and written with no `this.`."""
    holder = Source.enclosing(function, frozenset({"class_declaration", "record_declaration", "struct_declaration"}))
    body = holder.child_by_field_name("body") if holder is not None else None
    found: set[str] = set()
    for member in (body.named_children if body is not None else []):
        if member.type == "field_declaration":
            found.update(text_of(d.child_by_field_name("name") or d.named_children[0]) for d in descendants(member) if d.type == "variable_declarator")
    return found


def kept_value(node) -> str:
    """The slot an expression answers with: what is left of `this.x!`, `*c.x`, `self.x.clone()`, `_x.Value`."""
    node = unwrap(node)
    if node is None:
        return ""
    text = re.sub(r"\s+", "", text_of(node)).lstrip("*&")
    return re.sub(r"(?:\.(?:clone\(\)|cloned\(\)|as_ref\(\)|unwrap\(\)|get\(\)|Value)|[!?])+$", "", text)


def memo_stores(source: "Source", function, variables: set[str]) -> list[tuple[str, object]]:
    """(slot, store) for every slot that `function` tests, answers with and fills from a call: a result kept and reused, with no key.
    A slot filled by a constructor that reads nothing is a resource made once, not a result; so is one that the same callable hands to a
    finalizer: a handle the object owns and releases."""
    body = function.child_by_field_name("body")
    if body is None or FINALIZED.search(text_of(body)):
        return []
    lang = source.lang
    own = set(SELF_NAMES)
    holder = function.child_by_field_name("receiver")
    if holder is not None:
        own.update(re.findall(r"\(\s*([A-Za-z_]\w*)\s", text_of(holder)))
    bare = set(variables)
    if lang in ("java", "csharp"):
        bare |= class_fields(function)
    bare -= parameters_of(function)

    def slot(text: str) -> bool:
        parts = text.split(".")
        return (len(parts) == 2 and parts[0] in own and bool(re.fullmatch(r"#?\w+", parts[1]))) or text in bare

    computed: set[str] = set()  # locals bound to a call's answer
    stores, answered, tests = [], set(), []
    for inner in descendants(body, stop=CALLABLES):
        if inner.type in IFS | CONDITIONALS | {"elif_clause"}:
            named = inner.named_children
            condition = inner.child_by_field_name("condition") or (named[1] if lang == "python" and len(named) == 3 else named[0] if named else None)
            if condition is not None:
                tests.append(re.sub(r"\s+", " ", text_of(condition)))
        elif inner.type in RETURNS:
            values = list(inner.named_children)
            while values:
                value = unwrap(values.pop())
                if value is None:
                    continue
                if value.type in CONDITIONALS or value.type in ("expression_list", "tuple_expression"):
                    values.extend(value.named_children)
                else:
                    answered.add(kept_value(value))
        elif inner.type in BINDINGS and len(inner.named_children) >= 2:
            left = inner.child_by_field_name("left") or inner.child_by_field_name("name") or inner.child_by_field_name("pattern") or inner.named_children[0]
            right = handed_on(lang, Source.initialiser(inner) or inner.named_children[-1])
            while right is not None and right.type in ("await", "try_expression", "expression_list") and right.named_children:
                right = handed_on(lang, right.named_children[0])
            if right is None:
                continue
            target = re.sub(r"\s+", "", text_of(unwrap(left) or left)).lstrip("*")
            made = right.type in CALLS | CONSTRUCTIONS or text_of(right) in computed
            if right.type in CONSTRUCTIONS or right.type in CALLS and re.search(r"(?:^|::|\.)(?:new|default|New[A-Z]\w*|[A-Z]\w*)$", callee(lang, right)[1]):
                made = any(FIELD_OF.search(text_of(a)) for a in arguments(right) if a is not None)
            if made:
                computed.add(target)
                if slot(target):
                    stores.append((target, inner))
    out = []
    for owner, store in stores:
        value = Source.initialiser(store) or store.named_children[-1]
        local = kept_value(handed_on(lang, value))
        read = rf"(?<![\w.]){re.escape(owner)}(?![\w(])"
        if any(re.search(read, t) for t in tests) and (owner in answered or local in answered):
            out.append((owner, store))
    return out


def unset_branch_nodes(source: "Source", node) -> list:
    """(member, branch) for every branch under `node` that runs when a member is unset: of an `if`, a conditional expression, a
    switch or a match, an `if let` and a `let else`."""
    kind, lang = node.type, source.lang
    out: list = []
    if kind in IFS or kind == "elif_clause" or kind in CONDITIONALS:
        named = node.named_children
        condition = node.child_by_field_name("condition") or (named[1] if lang == "python" and len(named) == 3 else named[0] if named else None)
        if condition is None:
            return out
        if lang == "python" and kind == "conditional_expression" and len(named) == 3:
            branches = {"then": named[0], "else": named[2]}
        elif kind in CONDITIONALS:
            arms = [c for c in named if not same(c, condition)]
            branches = dict(zip(("then", "else"), arms))
        else:
            branches = {"then": node.child_by_field_name("consequence") or node.child_by_field_name("body") or (named[1] if len(named) > 1 else None),
                        "else": node.child_by_field_name("alternative")}
        if condition.type == "let_condition":
            pattern, value = condition.child_by_field_name("pattern"), condition.child_by_field_name("value")
            member = source.member_of(squeeze(text_of(value))) if value is not None else ""
            tested = {"else": member} if member and pattern is not None and text_of(pattern).startswith("Some") else {}
        else:
            tested = source.unset_branches(condition)
        out.extend((member, branches[side]) for side, member in tested.items() if branches.get(side) is not None)
    elif kind == "let_declaration" and node.child_by_field_name("alternative") is not None:
        pattern, value = node.child_by_field_name("pattern"), node.child_by_field_name("value")
        member = source.member_of(squeeze(text_of(value))) if value is not None else ""
        if member and pattern is not None and text_of(pattern).startswith("Some"):
            out.append((member, node.child_by_field_name("alternative")))
    elif kind == "match_expression":
        subject, body = node.child_by_field_name("value"), node.child_by_field_name("body")
        arms = [a for a in (body.named_children if body is not None else []) if a.type == "match_arm"]
        patterns = [text_of(a.child_by_field_name("pattern")).strip() for a in arms]
        member = source.member_of(squeeze(text_of(subject))) if subject is not None else ""
        if member and any(p.startswith("Some") for p in patterns):
            out.extend((member, a.child_by_field_name("value")) for a, p in zip(arms, patterns) if p in ("_", "None"))
    elif kind == "match_statement":
        subject = node.child_by_field_name("subject")
        member = source.member_of(squeeze(text_of(subject))) if subject is not None else ""
        if member:
            for case in descendants(node, stop=CALLABLES):
                if case.type == "case_clause" and re.match(r"case\s+None\b", text_of(case)):
                    out.append((member, case.child_by_field_name("consequence")))
    elif kind == "switch_statement" and lang == "typescript":
        subject, body = node.child_by_field_name("value"), node.child_by_field_name("body")
        member = source.member_of(squeeze(text_of(subject)).strip("()")) if subject is not None else ""
        if member and body is not None:
            for case in body.named_children:
                value = case.child_by_field_name("value")
                if value is not None and text_of(value) in ("undefined", "null"):
                    out.extend((member, statement) for statement in case.named_children if not same(statement, value))
    elif kind == "expression_switch_statement":
        subject = node.child_by_field_name("value")
        member = source.member_of(squeeze(text_of(subject))) if subject is not None else ""
        for case in node.named_children:
            if case.type != "expression_case":
                continue
            value = case.child_by_field_name("value")
            tests = [text_of(v) for v in (value.named_children if value is not None else [])]
            if member and any(re.fullmatch(ABSENT, t) for t in tests):
                out.append((member, case))
            elif subject is None:
                for test in tests:
                    for operand, side in unset_operands(squeeze(test)):
                        if side == "then" and source.member_of(operand):
                            out.append((source.member_of(operand), case))
    elif kind == "switch_expression" and lang == "csharp":
        named = node.named_children
        member = source.member_of(squeeze(text_of(named[0]))) if named else ""
        if member:
            for arm in named[1:]:
                if arm.type == "switch_expression_arm" and len(arm.named_children) >= 2 and text_of(arm.named_children[0]) == "null":
                    out.append((member, arm.named_children[-1]))
    return [(member, branch) for member, branch in out if branch is not None]


# ---- VALIDATE: a rejection of the caller's value

# what answers with an error instead of a value: the error catalogue's accessor, an error constructor, Rust's `Err`
RAISING_CALL = re.compile(r"(?i:host_?errors?(?:on)?\b|\berrors\.New$|\bfmt\.Errorf$|^panic$|^Err$|invalid_?argument$)|[a-z0-9](?:Error|Exception)$")
# a call that takes something: its answer is not the value the callable was given (a getter and a keyed read are)
ANSWERED = re.compile(r"""\w(?:<[^<>]*>)?\((?!\s*["']\w+["']\s*\))[^()]*[^()\s][^()]*\)""")
RAISES = frozenset({"throw_statement", "throw_expression", "raise_statement"})
# the error Rust answered, handed on: a relay, not a rejection of the SDK's
RELAYED = re.compile(r"(?i)from_?envelope|raise_?from_?rust")
SIZE_OF = (re.compile(rf"\blen\(((?:[^()]|\(\))*)\)"), re.compile(r"(?:\?\.|\.)(?:length|Length|Count|size|len)(?:\(\))?(?![\w(])"))
COMPARED = rf"""(?P<x>{CHAIN})\s*(?:===?|!==?|<=?|>=?)\s*(?:-?\d[\w.]*|"[^"]*"|'[^']*'|true\b|false\b)"""


def raises(lang: str, node) -> bool:
    """Whether running `node` answers with an error the SDK makes."""
    for inner in descendants(node):
        if inner.type in RAISES:
            if not RELAYED.search(text_of(inner)):
                return True
        elif inner.type == "macro_invocation" and re.match(r"(?:panic|bail|anyhow|unreachable)!", text_of(inner)):
            return True
        elif inner.type in CALLS or inner.type == "object_creation_expression":
            name, whole = callee(lang, inner) if inner.type in CALLS else ("", text_of(inner.child_by_field_name("type") or inner))
            if RAISING_CALL.search(whole) and not RELAYED.search(text_of(inner)):
                return True
    return False


def parameters_of(function) -> set[str]:
    """The names a callable is given (its receiver included)."""
    found: set[str] = set()
    for field in ("parameters", "parameter", "receiver"):
        holder = function.child_by_field_name(field)
        if holder is None:
            continue
        for entry in (holder.named_children if holder.named_children else [holder]):
            if entry.type in ("identifier", "self_parameter"):
                found.add(text_of(entry).lstrip("&").split()[-1])
                continue
            named = entry.child_by_field_name("name") or entry.child_by_field_name("pattern")
            if entry.type == "parameter_declaration":  # Go: `a, b string`
                found.update(text_of(c) for c in entry.children if c.type == "identifier")
                continue
            nodes = [named] if named is not None else [c for c in entry.named_children if c.type == "identifier"][:1]
            for node in nodes:
                found.update(text_of(d) for d in descendants(node) if d.type in ("identifier", "shorthand_property_identifier_pattern", "self"))
    return found


class Rejections:
    """The view of a source that unset_branch_nodes reads to find the branches that run when a value of the caller's is refused."""

    def __init__(self, source: "Source") -> None:
        self.source, self.lang = source, source.lang
        self.given: set[str] = set()
        self._given: "dict[int | None, set[str]]" = {}  # by the innermost callable: every node in it was given the same
        self._calls: "dict[str, list] | None" = None

    @staticmethod
    def _class_of(node) -> str:
        holder = Source.enclosing(node, CLASSES)
        name = holder.child_by_field_name("name") if holder is not None else None
        return text_of(name) if name is not None else ""

    def answered_parameters(self, function) -> set[str]:
        """The parameters of `function` that every call of it in this source fills with the answer of another call (`parse(native_read())`):
        what a callee was given by native code or a conversion is not the caller's value."""
        name = function.child_by_field_name("name")
        holder = function.child_by_field_name("parameters")
        if name is None or holder is None:
            return set()
        if self._calls is None:
            self._calls = {}
            for node in descendants(self.source.tree.root_node):
                if node.type in CALLS:
                    called, whole = callee(self.lang, node)
                    owner = whole[: -len(called)].rstrip(".?!: ") if called else ""
                    if not owner or owner in SELF_NAMES or owner == self._class_of(node):  # `JsonDocument.Parse` is another callable
                        self._calls.setdefault(called, []).append(arguments(node))
        calls = self._calls.get(text_of(name), [])
        entries = [e for e in holder.named_children if e.type != "self_parameter" and text_of(e) not in ("self", "cls")]
        out: set[str] = set()
        for position, entry in enumerate(entries):
            if calls and all(len(c) > position and c[position] is not None and (c[position].type in CALLS or c[position].type in STRINGS) for c in calls):
                named = entry.child_by_field_name("name") or entry.child_by_field_name("pattern") or entry
                out.add(text_of(named).split(":")[0].strip())
        return out

    def enter(self, node) -> None:
        """The values the callable holding `node` was given: its parameters and those of the callables around it, and every local bound
        to one of them or a member of one without a call (a call's answer is not the caller's value)."""
        holders = []
        holder = node.parent
        while holder is not None:
            if holder.type in CALLABLES:
                holders.append(holder)
            holder = holder.parent
        inner_most = holders[0].id if holders else None
        if inner_most in self._given:
            self.given = self._given[inner_most]
            return
        self.given = set(SELF_NAMES)
        for function in holders:
            self.given |= parameters_of(function) - self.answered_parameters(function)
        for function in holders[:1]:
            for inner in descendants(function, stop=CALLABLES):
                if inner.type not in BINDINGS or len(inner.named_children) < 2:
                    continue
                left = inner.child_by_field_name("left") or inner.child_by_field_name("name") or inner.child_by_field_name("pattern") or inner.named_children[0]
                right = Source.initialiser(inner) or inner.named_children[-1]
                value = unwrap(right)
                if value is not None and not same(value, left) and value.type in NAMES and self.member_of(squeeze(text_of(value))):
                    self.given.update(re.findall(r"[A-Za-z_]\w*", text_of(left)))
        self._given[inner_most] = self.given

    def member_of(self, operand: str) -> str:
        """`operand` when it reads a value of the caller's, else ""."""
        if ANSWERED.search(operand):
            return ""
        chain = re.sub(r"\([^()]*\)|\[[^\[\]]*\]", "", operand.lstrip("*&!"))
        parts = re.findall(r"[A-Za-z_]\w*", chain)
        if not parts or parts[0] not in self.given:
            return ""
        if parts[0] in SELF_NAMES:
            return operand if len(parts) > 1 and self.source.is_member(parts[1]) else ""
        return operand

    def unset_branches(self, condition) -> dict[str, str]:
        tested = squeeze(text_of(condition)) if condition is not None else ""
        tested = SIZE_OF[1].sub("", SIZE_OF[0].sub(r"\1", tested))
        out: dict[str, str] = {}
        for operand, branch in unset_operands(tested):
            if self.member_of(operand):
                out.setdefault(branch, operand)
        for atom in split_condition(tested):
            compared = re.fullmatch(COMPARED, atom.strip("() "))
            if compared and self.member_of(compared.group("x")):
                for branch in ("then", "else"):
                    out.setdefault(branch, compared.group("x"))
        return out


def after_return(node) -> list:
    """The statements that follow an `if` whose body always leaves: they are what runs otherwise."""
    consequence = node.child_by_field_name("consequence") or node.child_by_field_name("body")
    if node.child_by_field_name("alternative") is not None or consequence is None:
        return []
    last = consequence
    while last is not None and last.type in ("block", "statement_block", "statement_list") and last.named_children:
        last = last.named_children[-1]
    while last is not None and last.type == "expression_statement" and last.named_children:
        last = last.named_children[0]
    if last is None or last.type not in RETURNS:
        return []
    statement = node.parent if node.parent is not None and node.parent.type == "expression_statement" else node
    out, following = [], statement.next_named_sibling
    while following is not None:
        out.append(following)
        following = following.next_named_sibling
    return out


def rejections(view: "Rejections", node) -> list:
    """The nodes at which `node` answers a caller's absent, empty, falsy or out-of-range value with an error."""
    kind, lang = node.type, view.lang
    if kind not in IFS | CONDITIONALS | {"elif_clause", "let_declaration", "match_expression", "match_statement", "switch_statement",
                                          "expression_switch_statement", "switch_expression", "binary_expression", "boolean_operator",
                                          "call_expression", "method_invocation", "invocation_expression"}:
        return []
    view.enter(node)
    out = [branch for _, branch in unset_branch_nodes(view, node) if raises(lang, branch)]
    if kind in IFS:
        condition = node.child_by_field_name("condition") or (node.named_children[0] if node.named_children else None)
        if "else" in view.unset_branches(condition):
            out += [statement for statement in after_return(node) if raises(lang, statement)]
    elif kind in ("binary_expression", "boolean_operator") and operator_of(node) in ("??", "||", "or"):
        left, right = node.child_by_field_name("left"), node.child_by_field_name("right")
        if left is not None and right is not None and view.member_of(squeeze(text_of(left))) and raises(lang, right):
            out.append(node)
    elif kind in CALLS:  # `.ok_or_else(|| ..)`, `.orElseThrow(..)`, `requireNonNull(x, ..)`
        name, whole = callee(lang, node)
        given = [a for a in arguments(node) if a is not None]
        if re.match(r"(?:ok_or|ok_or_else|orElseThrow|expect)$", name):
            receiver = whole[: -len(name)].rstrip(".?: ")
            if view.member_of(squeeze(receiver)) and (name == "expect" or any(raises(lang, a) for a in given)):
                out.append(node)
        elif re.match(r"(?:requireNonNull|ThrowIfNull\w*|ThrowIfNegative\w*|ThrowIfZero)$", name) and given and view.member_of(squeeze(text_of(given[0]))):
            out.append(node)
    return out


# ---- ERR-TEXT: an error value of the SDK's own, built where no error constructor is named

# `class T extends E` / `class T : E` / `class T(E)`, and what implements a language's error interface
ERROR_DECLARATION = {
    "go": re.compile(r"^func\s+\(\s*(?:\w+\s+)?\*?(?P<name>\w+)(?:\[[^\]]*\])?\s*\)\s+Error\s*\(\s*\)\s+string", re.M),
    "rust": re.compile(r"\bimpl\s+(?:(?:std|core)::(?:error::)?)?(?:error::)?Error\s+for\s+(?P<name>\w+)"),
    "typescript": re.compile(r"\bclass\s+(?P<name>\w+)(?:<[^>{]*>)?\s+extends\s+(?P<base>[\w.]+)"),
    "java": re.compile(r"\b(?:class|record)\s+(?P<name>\w+)(?:<[^>{]*>)?(?:\([^)]*\))?\s+extends\s+(?P<base>[\w.]+)"),
    "csharp": re.compile(r"\b(?:class|record)\s+(?P<name>\w+)(?:<[^>{]*>)?(?:\([^)]*\))?\s*:\s*(?P<base>[\w.]+)"),
    "python": re.compile(r"^\s*class\s+(?P<name>\w+)\s*\(\s*(?P<base>[\w.]+)", re.M),
}
# a base that is an error whatever this text declares
ERROR_BASE = re.compile(r"(?:^|\.)(?:\w*(?:Error|Exception)|BaseException|Throwable)$")


def error_types(lang: str, texts: "list[str]") -> frozenset[str]:
    """The types the sources declare that are errors of the language, whatever they are called (Go: a type with an `Error() string`
    method; Rust: an `impl Error`; the others: a class under an exception class, at any depth)."""
    found: set[str] = set()
    declared: list[tuple[str, str]] = []
    for text in texts:
        for match in ERROR_DECLARATION[lang].finditer(text):
            if "base" in match.groupdict():
                declared.append((match.group("name"), match.group("base")))
            else:
                found.add(match.group("name"))
    changed = True
    while changed:
        changed = False
        for name, base in declared:
            if name not in found and (ERROR_BASE.search(base) or base.split(".")[-1] in found):
                found.add(name)
                changed = True
    return frozenset(found)


def built_type(lang: str, node) -> str:
    """The type a node makes a value of: a literal, a `new`, a conversion or a call of the type."""
    kind = node.type
    if kind in ("composite_literal", "object_creation_expression"):
        named = node.child_by_field_name("type")
    elif kind == "new_expression":
        named = node.child_by_field_name("constructor")
    elif kind == "struct_expression":
        named = node.child_by_field_name("name")
    elif kind in CALLS and lang in ("python", "go", "rust"):
        named = node.child_by_field_name("function")
        if lang != "python" and named is not None and named.type != "identifier":
            return ""  # `failure.Error()` calls a method; only a bare type name makes a value of the type
    else:
        return ""
    if named is None:
        return ""
    whole = re.sub(r"<.*>|\[.*\]", "", text_of(named))
    return re.split(r"\.|::", whole)[-1].strip()


@cache
def catalogue_types(root: Path) -> frozenset[str]:
    """The names the error types of the catalogue have in the six SDKs: the base, and `<type>Error` / `<type>Exception` of every code."""
    spec = json.loads((root / "crates/ish-core/schemas/error-codes.json").read_text(encoding="utf-8"))
    kinds = {entry["type"] for group in ("codes", "host_codes") for entry in spec[group].values()}
    return frozenset({"IshError", "IshException", "Error"} | {kind + suffix for kind in kinds for suffix in ("Error", "Exception", "")})


def renders_the_catalogue(lang: str, node, root: Path) -> bool:
    """Whether the value is of a type the error catalogue names and no words are written into it: what the generated error module does
    with the code, message and details it was given."""
    return built_type(lang, node) in catalogue_types(root) and not any(
        d.type in STRINGS and filled_string(d) and re.search(r"\s", text_of(d).strip("\"'`")) for d in descendants(node, stop=CALLABLES))


def carries_what_was_raised(node) -> bool:
    """Whether the value only holds what Go itself raised or the C side said: a recovered panic, or a C string (the system loader's text).
    It words nothing and picks no code."""
    if any(filled_string(d) for d in descendants(node, stop=CALLABLES) if d.type in STRINGS):
        return False
    whole = text_of(node)
    if re.search(r"\bC\.GoString\(", whole):
        return True
    holder = node.parent
    while holder is not None:
        if holder.type in CALLABLES:
            return any(re.search(rf"(?<![\w.]){name}(?!\w)", whole.split("{", 1)[-1])
                       for name in re.findall(r"\b(\w+)\s*:?=\s*recover\(\)", text_of(holder)))
        holder = holder.parent
    return False


def forwards_a_factory(node) -> bool:
    """Whether the value is made by an anonymous function from its own parameters alone (`(message, details) => new X(message, details)`,
    a row of the generated code -> class table): it chooses nothing the caller of the function did not give it."""
    holder = Source.enclosing(node, CALLABLES)
    if holder is None or holder.type not in ANONYMOUS:
        return False
    given = parameters_of(holder) | {text_of(c) for c in holder.named_children if c.type == "identifier"}
    for child in holder.named_children:
        if child.type == "inferred_parameters":
            given |= {text_of(c) for c in child.named_children}
    call = node.child_by_field_name("arguments")
    names = [d for a in (call.named_children if call is not None else []) for d in descendants(a) if d.type == "identifier"]
    return bool(names) and all(text_of(d) in given for d in names if d.parent.type not in ("member_access_expression", "method_invocation"))


def reports_a_host_fact(node, root: Path) -> bool:
    """Whether the value is what the error catalogue is asked with, or what it is made from: its code is a host code of the catalogue
    (Go's `Failure{Code: ..}` of a load that failed before any library could word it, a call that takes that code) or a code the
    function was given or read from Rust's answer."""
    def forwarded(value) -> bool:
        value = unwrap(value)
        return value.type not in STRINGS or text_of(value).strip('"`') in catalogue_words(root)

    if node.type in CALLS:
        given = arguments(node)
        return bool(given) and given[0] is not None and given[0].type in STRINGS and text_of(given[0]).strip('"`') in catalogue_words(root)
    body = node.child_by_field_name("body")
    for entry in (body.named_children if body is not None else []):
        named = entry.named_children
        if entry.type == "base_field_initializer":
            return True
        if entry.type in ("keyed_element", "field_initializer") and len(named) >= 2 and canon(text_of(named[0])) == "code":
            return forwarded(named[-1])
        if entry.type == "shorthand_field_initializer" and canon(text_of(entry)) == "code":
            return True
    return False


def relays_the_envelope(node) -> bool:
    """Whether the node stands in a function that turns Rust's envelope into the language's error, and builds it from what that
    function was given: no words and no code are written into it."""
    if any(d.type in STRINGS and filled_string(d) for d in descendants(node, stop=CALLABLES)):
        return False
    holder = node.parent
    while holder is not None:
        if holder.type in CALLABLES:
            name = holder.child_by_field_name("name")
            if name is not None and RELAYED.search(text_of(name)):
                return True
        holder = holder.parent
    return False


# ---- the handler of a parse of the normalised answer ----------------------------------------------------------------

PARSE_CALL = re.compile(r"^(?:parse|[\w.]*(?:loads|JSON\.parse|readTree|json\.Unmarshal)|[\w.]*Deserialize(?:<[\w.]+>)?)$")
NORMALISED = re.compile(r"\b(?:answer|normali[sz]ed|text)\b")


def parses_the_answer_only(node) -> bool:
    """Whether the only calls in `node` are parses of the normalised answer, and there is one."""
    calls = [d for d in descendants(node, stop=CALLABLES) if d.type in CALLS]
    parses = []
    for call in calls:
        named = call.child_by_field_name("function") or call.child_by_field_name("name")
        given = call.child_by_field_name("arguments")
        if named is None or given is None:
            return False
        whole = text_of(call).split("(", 1)[0].strip()
        parses.append(bool(PARSE_CALL.match(whole) and NORMALISED.search(text_of(given))))
    return bool(parses) and all(parses)


def maps_the_error_of_a_parse(node) -> bool:
    """Whether a Rust call is `.map_err(..)` on a `serde_json` parse of the normalised answer: its argument is the handler."""
    function = node.child_by_field_name("function")
    if function is None or function.type != "field_expression" or text_of(function.child_by_field_name("field")) != "map_err":
        return False
    parse = function.child_by_field_name("value")
    given = parse.child_by_field_name("arguments") if parse.type == "call_expression" else None
    return given is not None and text_of(parse).startswith("serde_json::from_") and bool(NORMALISED.search(text_of(given)))


@functools.lru_cache(maxsize=4)
def parsed(lang: str, text: str, root: Path) -> "Source":
    """One parse of a text for all that reads it."""
    return Source(lang, text, root)


# What a lookup in a table of entry points is called by, and what a task that can fail is awaited as.
LOOKUP = re.compile(r"\b(?:TryGetValue|containsKey|ContainsKey|getOrDefault|get|has|contains)\s*\(|,\s*ok\s*:?=|\bnot in\b|\bin\b")
TASK = re.compile(r"\b(?:spawn\w*|join\w*)\s*(?:::)?[<(]")
# The names of the calls that ask Rust to word a state.
ASKS = re.compile(r"(?i)require(?:_?state|request)?|refuse")


def missed_lookup_branches(node) -> list:
    """The branches of a conditional taken when a table holds no entry: the other arm of a lookup, or the arm of its negation."""
    condition = node.child_by_field_name("condition")
    if condition is None or not LOOKUP.search(text_of(condition)):
        return []
    negated = re.match(r"\s*\(?\s*(?:!|not\b)", text_of(condition)) or " not in " in text_of(condition)
    branch = node.child_by_field_name("consequence" if negated else "alternative")
    return [branch] if branch is not None else []


def task_failure_handlers(node) -> list:
    """What runs when an awaited task failed: the argument of `.map_err` on it, or the handlers of a `try` that waits for it."""
    function = node.child_by_field_name("function")
    if node.type == "call_expression" and function is not None and function.type == "field_expression" \
            and text_of(function.child_by_field_name("field")) == "map_err" and TASK.search(text_of(function.child_by_field_name("value"))):
        return [node.child_by_field_name("arguments")]
    body = node.child_by_field_name("body")
    if node.type == "try_statement" and body is not None and TASK.search(text_of(body)):
        return [c for c in node.children if c.type in ("except_clause", "catch_clause")]
    return []


@functools.lru_cache(maxsize=64)
def observed_failure_lines(lang: str, text: str, subject: str) -> "frozenset[int]":
    """The lines that stand where the failure a host finds itself is handled: for a table without an entry (`open_entry`) the branch of
    the missed lookup, for a failed task the handler of the task, and the body of a callable called from such a handler alone."""
    source = parsed(lang, text, ROOT)
    nodes = list(descendants(source.tree.root_node))

    def lines_of(node) -> range:
        return range(source.line(node), source.line(node) + node.end_point[0] - node.start_point[0] + 1)

    handlers = [h for node in nodes for h in (missed_lookup_branches(node) if subject == "open_entry" else task_failure_handlers(node))]

    def within(node) -> bool:
        return any(h.start_byte <= node.start_byte and node.end_byte <= h.end_byte for h in handlers)

    calls: "dict[str, list]" = {}
    for node in nodes:
        named = node.child_by_field_name("function") or node.child_by_field_name("name") if node.type in CALLS else None
        if named is not None:
            calls.setdefault(text_of(named).split("<")[0].split("::")[-1].split(".")[-1], []).append(node)
    for node in nodes:
        name = node.child_by_field_name("name") if node.type in CALLABLES else None
        sites = calls.get(text_of(name), []) if name is not None else []
        if sites and all(within(site) for site in sites):
            handlers.append(node)
    asked = [call for name, sites in calls.items() if ASKS.fullmatch(name) for call in sites]
    return frozenset(source.line(c) for c in asked) - frozenset(source.line(c) for c in asked if not within(c))


FORGET_CALL = re.compile(r"(?:^|\.)[Ff]orget\w*$")


def forgetting_handler_lines(lang: str, text: str) -> "frozenset[int]":
    """The lines of a failure handler (`catch`, `except`, Go's `if err != nil`) that drop the causes a session holds without
    asking Rust: a call with no argument of `forget`, or of a callable of the same source that forgets."""
    source = parsed(lang, text, ROOT)
    nodes = list(descendants(source.tree.root_node))

    def callee(node) -> str:
        arguments = node.child_by_field_name("arguments")
        return text_of(node)[: arguments.start_byte - node.start_byte] if arguments is not None else ""

    def forgets(node) -> bool:
        return node.type in CALLS and bool(FORGET_CALL.search(callee(node)))

    wrappers = {text_of(name) for node in nodes if node.type in CALLABLES and (name := node.child_by_field_name("name")) is not None
                and any(forgets(inner) for inner in descendants(node))}
    wrappers -= {"close", "Close", "closeAsync", "release"}  # an explicit close is a release Rust knows as one

    def drops(node) -> bool:
        arguments = node.child_by_field_name("arguments") if node.type in CALLS else None
        return arguments is not None and not arguments.named_children and (forgets(node) or callee(node).split(".")[-1] in wrappers)

    handlers = [node for node in nodes if node.type in ("except_clause", "catch_clause")]
    if lang == "go":
        handlers += [node.child_by_field_name("consequence") for node in nodes if node.type == "if_statement"
                     and re.search(r"\berr\s*!=\s*nil\b", text_of(node.child_by_field_name("condition")))]
    return frozenset(source.line(node) for handler in handlers for node in descendants(handler) if drops(node))


@functools.lru_cache(maxsize=64)
def parse_handler_lines(lang: str, text: str) -> "frozenset[int]":
    """The lines of the handlers of a parse of the normalised answer and of nothing else: the `catch` or `except` of a `try` whose
    calls are that parse, and in Go the branch taken on that parse's error."""
    source = parsed(lang, text, ROOT)
    found: "set[int]" = set()
    for node in descendants(source.tree.root_node):
        handlers = []
        if node.type == "try_statement":
            body = node.child_by_field_name("body")
            if body is not None and parses_the_answer_only(body):
                handlers = [c for c in node.children if c.type in ("except_clause", "catch_clause")]
        elif lang == "go" and node.type == "if_statement":
            first = node.child_by_field_name("initializer")
            if first is not None and parses_the_answer_only(first):
                handlers = [node.child_by_field_name("consequence")]
        elif lang == "rust" and node.type == "call_expression" and maps_the_error_of_a_parse(node):
            handlers = [node.child_by_field_name("arguments")]
        for handler in handlers:
            found.update(range(source.line(handler), source.line(handler) + handler.end_point[0] - handler.start_point[0] + 1))
    return frozenset(found)


# ---- an error of Rust that nobody reads ------------------------------------------------------------------------------

ASYNC_CALL = re.compile(r"(?:Async|_async)$")
CLOSE_NAME = re.compile(r"(?i)^(?:close|finish|dispose|release)")
FUTURE_MAKERS = re.compile(r"^(?:Task\.Run|Task\.Factory\.StartNew|CompletableFuture\.(?:runAsync|supplyAsync)|asyncio\.(?:create_task|ensure_future)|core\.Spawn)$")
VOID_CONSUMERS = frozenset({"ifPresent", "ifPresentOrElse", "forEach", "forEachOrdered", "thenRun", "thenAccept"})
LAMBDAS = frozenset({"lambda", "lambda_expression", "arrow_function"})


def called(call) -> "tuple[str, str]":
    """What a call node calls: the whole spelling before its arguments, and the last name of it."""
    given = call.child_by_field_name("arguments")
    whole = text_of(call)[: given.start_byte - call.start_byte] if given is not None else text_of(call)
    whole = re.sub(r"<.*>$|\[.*\]$", "", whole.strip())
    return whole, re.split(r"\.|::", whole)[-1].strip()


def unobserved(lang: str, node, void: "frozenset[str] | set[str]" = frozenset()) -> str:
    """What a node throws away, where no caller can read its error: a future (of an asynchronous call, or made of a close) that is a
    statement or the body of a lambda whose value is not used, and in Go a close whose error result is not read."""
    if node.type == "expression_statement" and node.named_child_count:
        inner = node.named_children[0]
    elif node.type in ("go_statement", "defer_statement") and node.named_child_count:
        inner = node.named_children[0]
    elif lang == "python" and node.type == "call" and node.parent is not None and node.parent.type in ("block", "module"):
        inner = node  # this grammar does not wrap an expression in a statement
    elif node.type in LAMBDAS:
        call = node.parent.parent if node.parent is not None else None
        if call is None or call.type not in CALLS or called(call)[1] not in VOID_CONSUMERS:
            return ""
        inner = node.child_by_field_name("body")
    else:
        return ""
    while inner is not None and inner.type in ("unary_expression", "parenthesized_expression") and inner.named_child_count:
        inner = inner.named_children[-1]
    if inner is None or inner.type not in CALLS:
        return ""
    whole, name = called(inner)
    if "ish_ffi_" in whole:
        return ""  # a C function of the library, whatever its name ends with, is a plain call
    if ASYNC_CALL.search(name) and name not in void:
        return "a future nobody observes"
    given = inner.child_by_field_name("arguments")
    if FUTURE_MAKERS.match(whole) and given is not None and any(CLOSE_NAME.match(text_of(d)) for d in descendants(given) if d.type in ("identifier", "property_identifier", "field_identifier")):
        return "a future of a close nobody observes"
    if lang == "go" and re.match(r"(?:Close|Finish)", name) and not of_the_system(node, inner):
        return "a close whose error nobody reads"
    return ""


def of_the_system(statement, call) -> bool:
    """Go: whether what is closed was made, in the same function, by a call of the operating system's packages and by nothing else,
    so its error is none of Rust's."""
    holder = Source.enclosing(statement, CALLABLES)
    function = call.child_by_field_name("function")
    closed = function.child_by_field_name("operand") if function is not None else None
    if holder is None or closed is None:
        return False
    made = []
    for node in descendants(holder):
        if node.type in ("short_var_declaration", "assignment_statement"):
            left, right = node.child_by_field_name("left"), node.child_by_field_name("right")
            targets = left.named_children if left is not None else []
        elif node.type == "var_spec":
            targets, right = node.children_by_field_name("name"), node.child_by_field_name("value")
        else:
            continue
        values = right.named_children if right is not None else []
        for position, target in enumerate(targets):
            if values and text_of(target) == text_of(closed):
                made.append(values[position if len(values) == len(targets) else 0])
    return bool(made) and all(v.type == "call_expression" and re.match(r"(?:os|syscall)\.\w+$", called(v)[0]) for v in made)


IN_PLACE = "a value of the SDK's own in place of a failed answer"


def answered_in_place(lang: str, node) -> bool:
    """Go: a branch taken on an error that returns a value of the SDK's own in place of the failed answer, or returns without the
    error having gone anywhere."""
    if lang != "go" or node.type != "if_statement":
        return False
    condition, branch = node.child_by_field_name("condition"), node.child_by_field_name("consequence")
    tested = re.match(r"(err|failed|failure)\s*!=\s*nil$", text_of(condition)) if condition is not None else None
    if tested is None or branch is None:
        return False
    name = tested[1]
    used = any(d.type == "identifier" and text_of(d) == name for d in descendants(branch, stop=CALLABLES))
    for statement in descendants(branch, stop=CALLABLES):
        if statement.type != "return_statement":
            continue
        given = statement.named_children[0].named_children if statement.named_child_count else []
        if any(d.type == "identifier" and re.match(r"(?i)\w*(?:err|fail)", text_of(d)) for value in given for d in descendants(value)):
            continue
        own = any(not (v.type in ("nil", "false") or re.fullmatch(r"""0|""|``|(?:func\(\)|[\w.\[\]]*)\s*\{\}""", text_of(v))) for v in given)
        if not used or own:
            return True
    return False


# ---- a failure reported and then answered for --------------------------------------------------------------------

# The one value that stands for a failed answer: the description's debug placeholder, as a literal, a template marker or the constant of it.
PLACEHOLDER = re.compile(r"<redacted>|%%(?:REDACTED|placeholder|PLACEHOLDER)%%|@@REDACTED@@|PLACEHOLDER\b|ffi::debug_placeholder\(\)")
HANDLERS = frozenset({"catch_clause", "except_clause"})
ASSIGNMENTS = frozenset({"assignment", "assignment_expression", "assignment_statement", "augmented_assignment", "augmented_assignment_expression",
                         "compound_assignment_expr"})
VALUELESS = re.compile(r"^return\s*;?$")
IDENTIFIERS = frozenset({"identifier", "field_identifier", "property_identifier", "shorthand_property_identifier", "shorthand_field_identifier"})
RAISES_HERE = frozenset({"throw_statement", "throw_expression", "raise_statement", "try_expression"})
LEAVES = frozenset({"return_statement", "return_expression", "throw_statement", "throw_expression", "raise_statement", "continue_statement",
                    "break_statement", "continue_expression", "break_expression", "yield_statement"})
BLOCKS = frozenset({"block", "statement_block", "statement_list"})
# what hands an error to whoever waits for the result, in the languages' own libraries
DELIVERS = frozenset({"reject", "completeExceptionally", "set_exception", "SetException", "TrySetException", "FromException", "onError",
                      "panic", "resume_unwind", "unreachable"})
# the methods that answer a value of their own for a `Result` or an `Option` that holds none
FILLS = frozenset({"unwrap_or", "unwrap_or_default", "unwrap_or_else", "map_or", "map_or_else", "or", "or_else", "is_some_and", "is_none_or"})
ADDS = frozenset({"append", "add", "Add", "push", "put", "set", "extend", "update", "insert", "TryAdd", "offer"})
FAILED_NAME = re.compile(r"(?i)err|fail|refus|\brecover\b")
REPORTED = "a failure reported and answered with a value of the SDK's"
CARRIED_ON = "a failure reported, after which a value the failed call did not give is used"
RECOVERED = "a panic recovered and thrown away"


def names_of(node) -> "set[str]":
    return {text_of(d) for d in descendants(node) if d.type in IDENTIFIERS} if node is not None else set()


def later_siblings(node):
    holder = node.parent
    return [s for s in holder.named_children if s.start_byte >= node.end_byte] if holder is not None else []


def last_name_of(call) -> str:
    return called(call)[1].rstrip("!?")


def raised(body) -> bool:
    """Whether the block throws, panics or passes a failure up."""
    for d in [body, *descendants(body, stop=CALLABLES)]:
        if d.type in RAISES_HERE:
            return True
        if d.type == "macro_invocation" and re.match(r"(?:panic|unreachable|bail)\b", text_of(d)):
            return True
        if d.type in ("return_expression", "return_statement") and re.match(r"return\s+Err\b", text_of(d)):
            return True
        if d.type in CALLS and called(d)[0] in ("panic", "std::panic::resume_unwind", "resume_unwind"):
            return True
    return False


def values_given(lang: str, body) -> list:
    """The values the block answers: of its returns, and in Rust the value of the block itself."""
    out = []
    for d in [body, *descendants(body, stop=CALLABLES)]:
        if d.type in ("return_statement", "return_expression") and not PLACEHOLDER.search(text_of(d)):
            for value in d.named_children:
                out += value.named_children if value.type == "expression_list" else [value]
    if lang == "rust":
        tail = body
        while tail is not None and tail.type == "block":
            tail = tail.named_children[-1] if tail.named_child_count else None
        if tail is not None and tail.type not in ("expression_statement", "let_declaration", "unit_expression", "return_expression",
                                                  "line_comment", "block_comment"):
            out.append(tail)
    return out


def of_the_failure(value, errs: "set[str]") -> bool:
    """Whether the value is the failure itself, carries it, or is the placeholder."""
    text = text_of(value)
    return bool(PLACEHOLDER.search(text) or names_of(value) & errs or re.match(r"Err\b", text)
                or value.type in IDENTIFIERS and text in errs)


MEMBERS = frozenset({"member_access_expression", "member_expression", "selector_expression", "field_access", "attribute",
                     "field_expression", "method_invocation"})
WORDED = re.compile(r"(?:str|repr|format|String|string|fmt\.Sprint\w*|\w+\.format|String\.(?:valueOf|format)|string\.Format)$")


def carries(value, errs: "set[str]") -> bool:
    """Whether the value holds the failure itself, not only words or a fact read from it."""
    for d in [value, *descendants(value)]:
        if d.type not in IDENTIFIERS or text_of(d) not in errs:
            continue
        holder = d.parent
        if holder is not None and holder.type in MEMBERS and holder.start_byte == d.start_byte and holder.end_byte > d.end_byte:
            continue
        if holder is not None and holder.parent is not None and holder.parent.type in CALLS and WORDED.match(called(holder.parent)[0]):
            continue
        return True
    return False


def stores(lang: str, assignment, errs: "set[str]", local: "set[str]") -> bool:
    """Whether an assignment keeps the failure where someone outside the block reads it."""
    left, right = assignment.child_by_field_name("left"), assignment.child_by_field_name("right")
    if left is None or right is None or re.match(r"(?:var|[A-Z]\w*)\s", text_of(left)):
        return False
    if not (names_of(left) - local - {"_"}) and not re.search(r"[.\[]", text_of(left)):
        return False
    return carries(right, errs)


def hands_on(body, errs: "set[str]", helpers: "Helpers") -> bool:
    """Whether the failure leaves the block: it is thrown, answered, stored, or given to what delivers it."""
    if raised(body):
        return True
    local = declared_in(body)
    for d in [body, *descendants(body, stop=CALLABLES)]:
        if d.type in ASSIGNMENTS and stores(None, d, errs, local):
            return True
        if d.type in ("return_statement", "return_expression") and carries(d, errs):
            return True
        if d.type in CALLS:
            name = last_name_of(d)
            given = d.child_by_field_name("arguments")
            if given is not None and (name in helpers.deliver or name in DELIVERS or names_of(given) & DELIVERS) and (
                    names_of(given) & errs):
                return True
    return False


def declared_in(body) -> "set[str]":
    found = set()
    for d in descendants(body, stop=CALLABLES):
        if d.type in ("short_var_declaration", "let_declaration"):
            found |= names_of(d.child_by_field_name("left") or d.child_by_field_name("pattern"))
        elif d.type in ("variable_declarator", "var_spec"):
            found |= names_of(d.child_by_field_name("name"))
    return found


def writes(lang: str, body) -> "list[tuple[str, object]]":
    """(name, value) for what the block writes into something declared outside it."""
    local, out = declared_in(body), []
    for d in [body, *descendants(body, stop=CALLABLES)]:
        if d.type in ASSIGNMENTS:
            left, right = d.child_by_field_name("left"), d.child_by_field_name("right")
            targets = names_of(left) - local - {"_"}
            if targets:
                out.append((sorted(targets)[0], right))
    return out


def answers_of_its_own(lang: str, body, errs: "set[str]") -> bool:
    """Whether the block answers or writes a value that is neither the failure nor the placeholder."""
    if any(not of_the_failure(v, errs) for v in values_given(lang, body)):
        # Go: with the error beside it, the value beside is the zero the language asks for
        return True
    return any(v is None or not of_the_failure(v, errs) for _, v in writes(lang, body))


def leaves(body) -> bool:
    return any(d.type in LEAVES for d in [body, *descendants(body, stop=CALLABLES)])


def goes_on(statement, bound: "set[str]", gave_value: bool) -> bool:
    """Whether what follows `statement` uses what the failed call was to give, or answers in its place."""
    later = later_siblings(statement)
    for s in later:
        if bound & names_of(s):
            return True
        for d in [s, *descendants(s, stop=CALLABLES)]:
            if d.type in ("return_statement", "return_expression") and not VALUELESS.match(text_of(d)) and not PLACEHOLDER.search(text_of(d)):
                if gave_value or re.match(r"return\s+(?:true|false|True|False|-?\d[\d_.]*|\"[^\"]*\"|'[^']*')\s*;?$", text_of(d)):
                    return True
        if statement.parent is not None and statement.parent.type == "block" and gave_value and s is later[-1] \
                and s.type in IDENTIFIERS | {"integer_literal", "boolean_literal", "string_literal"}:
            return True
    return False


LITERAL = re.compile(r"""(?:true|false|-?\d[\d_.]*\w*|"[^"]*"|(?:Ok|Some)\((?:true|false|\d+|\(\))\)|\w+::default\(\))$""")


def answers_with_its_own(statement) -> bool:
    """Rust: whether what follows `statement` answers a literal, written there or bound to the name that is answered."""
    holder = statement.parent
    later = later_siblings(statement)
    for s in later:
        value = s.named_children[0] if s.type == "expression_statement" and s.named_child_count else s
        if value.type == "return_expression" and value.named_child_count:
            value = value.named_children[0]
        elif s is not later[-1] or s.type in ("expression_statement", "let_declaration"):
            continue
        if LITERAL.match(text_of(value)):
            return True
        for before in holder.named_children:
            if before.type == "let_declaration" and text_of(before.child_by_field_name("pattern")) == text_of(value):
                given = before.child_by_field_name("value")
                if given is not None and LITERAL.match(text_of(given)):
                    return True
    return False


def bound_by(node) -> "set[str]":
    """The names that the statements of `node` assign or declare."""
    if node is None:
        return set()
    found = declared_in(node)
    for d in [node, *descendants(node, stop=CALLABLES)]:
        if d.type in ASSIGNMENTS or d.type == "short_var_declaration":
            found |= names_of(d.child_by_field_name("left"))
        elif d.type in ("variable_declarator", "let_declaration"):
            found |= names_of(d.child_by_field_name("name") or d.child_by_field_name("pattern"))
    return found - {"_"}


def substitutes(node) -> bool:
    """Whether a statement of `node` answers or writes a value: a return with one that is not the placeholder, or an assignment."""
    return any(d.type in ASSIGNMENTS or d.type == "return_statement" and not VALUELESS.match(text_of(d)) and not PLACEHOLDER.search(text_of(d))
               for d in [node, *descendants(node, stop=CALLABLES)])


def returns_a_value(node) -> bool:
    return node is not None and any(d.type in ("return_statement", "return_expression") and not VALUELESS.match(text_of(d))
                                    for d in [node, *descendants(node, stop=CALLABLES)])


def statement_of(node):
    """The statement of a block that `node` stands in."""
    while node.parent is not None and node.parent.type not in BLOCKS | {"program", "module", "source_file", "compilation_unit"}:
        node = node.parent
    return node


def caught_names(lang: str, clause) -> "set[str]":
    if lang == "python":
        found = [d for d in clause.named_children if d.type == "as_pattern"]
        return names_of(found[0].named_children[-1]) if found else set()
    if lang == "typescript":
        return names_of(clause.child_by_field_name("parameter"))
    for d in descendants(clause, stop=BLOCKS):
        if d.type in ("catch_formal_parameter", "catch_declaration"):
            return names_of(d.child_by_field_name("name"))
    return set()


PRINTS = re.compile(r"(?i)(?:^|\.|::|->)(?:print\w*|fprint\w*|eprint\w*!?|write\w*|warn\w*!?|log\w*|unheard)$")


def tells(body, errs: "set[str]") -> bool:
    """Whether the block reports or logs the failure: a call that is given it, or one that writes a warning."""
    for d in [body, *descendants(body, stop=CALLABLES)]:
        if d.type in CALLS:
            given = d.child_by_field_name("arguments")
            if given is not None and names_of(given) & errs or PRINTS.search(called(d)[0]):
                return True
        if d.type == "macro_invocation" and (names_of(d) & errs or PRINTS.search(text_of(d).split("(")[0])):
            return True
    return False


NATIVE_SEED = re.compile(r"ish_ffi_|ish_go_|ish_core::ffi::c_api::ish_")


def canon_name(name: str) -> str:
    return name.replace("_", "").lower()


@functools.lru_cache(maxsize=None)
def entry_points(root: Path) -> "frozenset[str]":
    """The library's entry points of more than one word, as any language spells them: read from the C header."""
    header = root / "sdks/c/include/ish.h"
    names = re.findall(r"\bish_ffi_([a-z0-9]+_[a-z0-9_]+)\s*\(", header.read_text(encoding="utf-8")) if header.is_file() else []
    return frozenset(canon_name(n) for n in names)


def is_entry(call) -> bool:
    """Whether the call is one of the library itself."""
    return bool(NATIVE_SEED.search(called(call)[0])) or canon_name(last_name_of(call)) in entry_points(ROOT)


def calls_in(node):
    return (d for d in [node, *descendants(node)] if d.type in CALLS)


def bodies_beside(node, name: str) -> list:
    """What the source of `node` itself defines under `name`: functions, and closures bound to it. A plain call means one of them
    before it means a like-named function of another source."""
    root = node
    while root.parent is not None:
        root = root.parent
    found = []
    for d in descendants(root):
        if d.type in DEFINITIONS:
            given, body = d.child_by_field_name("name"), d.child_by_field_name("body")
        elif d.type == "variable_declarator":
            given, body = d.child_by_field_name("name"), d.child_by_field_name("value")
            body = body if body is not None and body.type in LAMBDAS else None
        else:
            continue
        if body is not None and given is not None and text_of(given) == name:
            found.append(body)
    return found


def given_to_a_holder(node, name: str) -> bool:
    """Whether `name` is a parameter of a callable around `node`."""
    holder = node.parent
    while holder is not None:
        if holder.type in DEFINITIONS and any(parameter == name for parameter, _ in defined(holder)[1]):
            return True
        holder = holder.parent
    return False


def call_reaches(call, helpers: "Helpers", seen: "frozenset[str]" = frozenset()) -> bool:
    if is_entry(call):
        return True
    if called(call)[0].startswith("std::"):
        return False  # the language's own library, whatever an SDK helper of the same last name does
    name = last_name_of(call)
    if called(call)[0] == name and given_to_a_holder(call, name):
        return False  # what a parameter runs is what the caller gave, judged where it was given
    if called(call)[0] == name and name not in seen:
        beside = bodies_beside(call, name)
        if beside:
            return all(any(call_reaches(d, helpers, seen | {name}) for d in calls_in(body)) for body in beside)
    return name in helpers.rust


def reaches_rust(node, helpers: "Helpers") -> bool:
    """Whether what `node` runs calls into the Rust library: itself, or through a helper of the SDK."""
    return node is not None and any(call_reaches(d, helpers) for d in calls_in(node))


def result_of_rust(value, helpers: "Helpers") -> bool:
    """Rust: whether `value` is the `Result` of a call into the library, as it is or mapped: not a member read from an answer."""
    while value is not None and value.type == "call_expression" and (function := value.child_by_field_name("function")) is not None \
            and function.type == "field_expression" and text_of(function.child_by_field_name("field")) in ("and_then", "map", "map_err", "ok"):
        value = function.child_by_field_name("value")
    if value is None or value.type != "call_expression":
        return value is not None and value.type == "identifier" and source_reaches(value, helpers)
    return value.child_by_field_name("function").type in ("identifier", "scoped_identifier") and call_reaches(value, helpers)


def a_fact_for_rust(body, values: list, helpers: "Helpers") -> bool:
    """Whether the block answers records from a callable whose results are given to the library: it tells Rust what could not be
    read, and Rust words it."""
    tried = body.parent.parent.child_by_field_name("body") if body.parent is not None and body.parent.parent is not None else None
    if tried is not None and any(
            d.type == "return_statement" and d.named_child_count and d.named_children[0].type in CALLS
            and call_reaches(d.named_children[0], helpers) for d in descendants(tried, stop=CALLABLES)):
        return False  # the guarded body answers what the library answered: a record in its place is that answer made up
    holder = body
    while holder is not None and holder.type not in DEFINITIONS:
        holder = holder.parent
    name = holder.child_by_field_name("name") if holder is not None else None
    return name is not None and text_of(name) in helpers.fed and all(
        any(d.type in ("object", "dictionary") for d in [v, *descendants(v)]) for v in values)


def source_reaches(value, helpers: "Helpers") -> bool:
    """Whether what a match or a chain reads came from the library: the expression, or the `let` that bound its name."""
    if value is None:
        return False
    if reaches_rust(value, helpers):
        return True
    name, holder = text_of(value).lstrip("&*"), value
    while holder.parent is not None:
        for before in holder.parent.named_children:
            if before.type == "let_declaration" and before.end_byte <= value.start_byte \
                    and text_of(before.child_by_field_name("pattern")) == name:
                return reaches_rust(before.child_by_field_name("value"), helpers)
        holder = holder.parent
    return False


def judged(lang: str, body, errs: "set[str]", helpers: "Helpers", statement, bound: "set[str]", gave_value: bool,
           of_rust: bool = False, whole=None) -> str:
    """The judgement of one block that runs when a call failed. `of_rust`: the call that failed is one of the library, so saying
    nothing of it excuses nothing. `whole`: the handler with what stands before its block (an exception filter)."""
    if body is None or hands_on(body, errs, helpers):
        return ""
    if not tells(whole if whole is not None else body, errs):
        if not of_rust:
            return ""
        values = values_given(lang, body)
        if values and (all(reaches_rust(v, helpers) for v in values) or a_fact_for_rust(body, values, helpers)):
            return ""  # the failure is handed to Rust as a fact, and Rust answers
    if answers_of_its_own(lang, body, errs):
        return REPORTED
    if not leaves(body) and statement is not None and goes_on(statement, bound, gave_value):
        return CARRIED_ON
    return ""


def reporting_closures(node) -> "set[str]":
    """Go: the local closures, beside a `recover`, that read the failure the enclosing function was given to report: what they
    make is of that failure."""
    errors, outer = set(), node
    while outer is not None:
        if outer.type in CALLABLES and outer.child_by_field_name("parameters") is not None:
            errors |= {name for name, kind in defined(outer)[1] if kind == "error"}
        outer = outer.parent
    found, holder = set(), node
    while holder.parent is not None:
        for before in holder.parent.named_children:
            if before.type == "short_var_declaration" and before.end_byte <= node.start_byte:
                right = before.child_by_field_name("right")
                if right is not None and any(d.type == "func_literal" and names_of(d) & errors for d in descendants(right, stop=())):
                    found |= names_of(before.child_by_field_name("left"))
        holder = holder.parent
    return found


def parameter_and_body(closure) -> "tuple[set[str], object]":
    parameters = closure.child_by_field_name("parameters") or closure.child_by_field_name("parameter")
    if parameters is None:
        parameters = next((c for c in closure.named_children if c.type in ("closure_parameters", "identifier", "inferred_parameters")), None)
    return names_of(parameters), closure.child_by_field_name("body")


def answered_for(lang: str, node, helpers: "Helpers | None" = None) -> str:
    """What `node` does when a call failed and it goes on with a value that the call did not give. The failure may be reported,
    logged or given to a helper first: none of that hands it on."""
    helpers = helpers or Helpers()
    kind = node.type
    if kind in HANDLERS:
        errs = caught_names(lang, node)
        body = node.child_by_field_name("body") or next((c for c in node.named_children if c.type in BLOCKS), None)
        tried = node.parent.child_by_field_name("body") if node.parent is not None else None
        return judged(lang, body, errs, helpers, node.parent, bound_by(tried), returns_a_value(tried), reaches_rust(tried, helpers), node)
    if lang == "go" and kind == "if_statement":
        condition = node.child_by_field_name("condition")
        first = node.child_by_field_name("initializer")
        if condition is None or "nil" not in text_of(condition):
            return ""
        failing = [d for d in [condition, *descendants(condition)] if d.type == "binary_expression" and text_of(d).endswith("!= nil")
                   and FAILED_NAME.search(text_of(d.child_by_field_name("left")))]
        passing = re.match(r"(?:\w+\.)*\w*(?:[Ee]rr|[Ff]ail)\w*\s*==\s*nil$", text_of(condition))
        body = node.child_by_field_name("consequence") if failing else node.child_by_field_name("alternative") if passing else None
        if body is None:
            return ""
        errs = set()
        for test in failing or [condition]:
            errs |= names_of(test.child_by_field_name("left"))
        before = [s for s in node.parent.named_children if s.end_byte <= node.start_byte]
        source = first if first is not None else before[-1] if before else None
        bound = bound_by(source) if source is not None and bound_by(source) & errs else set()
        errs |= bound_by(first)  if first is not None and "recover()" in text_of(first) else set()
        if "recover()" in text_of(condition) or first is not None and "recover()" in text_of(first):
            if hands_on(body, errs - {"recover"}, helpers):
                return ""
            closures = reporting_closures(node)
            if answers_of_its_own(lang, body, (errs - {"recover"}) | closures):
                return REPORTED
            answered = values_given(lang, body) + [v for _, v in writes(lang, body) if v is not None]
            return "" if any(names_of(v) & closures for v in answered) else RECOVERED
        found = judged(lang, body, errs, helpers, node, bound - errs, False)
        if not found and "||" in text_of(condition) and not leaves(body) and not hands_on(body, errs, helpers):
            return "a failure reported and then treated as an answer"
        return found
    if lang == "go" and kind == "expression_statement" and node.named_child_count and node.named_children[0].type == "call_expression":
        # a call takes the error of the assignment before it, and no test of the error stands between them
        call = node.named_children[0]
        given = names_of(call.child_by_field_name("arguments"))
        before = [s for s in node.parent.named_children if s.end_byte <= node.start_byte]
        if before and before[-1].type in ("short_var_declaration", "assignment_statement") \
                and not re.match(r"(?:os|syscall)\.", text_of(before[-1].child_by_field_name("right"))):
            left = names_of(before[-1].child_by_field_name("left"))
            errs = {n for n in left & given if FAILED_NAME.search(n)}
            read_later = any(carries(s, errs) for s in later_siblings(node))
            if errs and not read_later and last_name_of(call) not in helpers.deliver and goes_on(node, left - errs - {"_"}, False):
                return CARRIED_ON
    if lang == "go" and re.fullmatch(r"(?:_\s*=\s*)?recover\(\)", text_of(node)) and kind in ("assignment_statement", "expression_statement"):
        return RECOVERED
    if lang == "rust":
        if kind == "match_arm":
            pattern, value = node.child_by_field_name("pattern"), node.child_by_field_name("value")
            if pattern is None or not text_of(pattern).startswith("Err") or value is None:
                return ""
            errs = names_of(pattern) - {"Err"}
            if any(d.type in CALLS and called(d)[0] in errs for d in calls_in(value)):
                return ""  # what the arm is given back is run: it holds what the caller passed, not a failure
            if value.type == "block":
                match = node.parent.parent
                statement = statement_of(match)
                return judged(lang, value, errs, helpers, statement, bound_by(statement), False,
                              source_reaches(match.child_by_field_name("value"), helpers))
            if value.type in ("unit_expression", "return_expression", "continue_expression", "break_expression", "macro_invocation") \
                    and not re.match(r"return\s+\S", text_of(value)):
                return ""
            given = value.named_children[0] if value.type == "return_expression" else value
            told = tells(value, errs) or source_reaches(node.parent.parent.child_by_field_name("value"), helpers) and not reaches_rust(given, helpers)
            if not told or of_the_failure(given, errs) or hands_on(value, errs, helpers):
                return ""
            return REPORTED
        if kind == "let_declaration" and node.child_by_field_name("alternative") is not None:
            pattern, value = node.child_by_field_name("pattern"), node.child_by_field_name("value")
            if not text_of(pattern).startswith("Ok"):
                return ""
            return judged(lang, node.child_by_field_name("alternative"), set(), helpers, None, set(), False, source_reaches(value, helpers))
        if kind == "if_expression":
            condition = node.child_by_field_name("condition")
            if condition is not None and condition.type == "let_condition" and text_of(condition).startswith("let Err"):
                errs = names_of(condition.child_by_field_name("pattern")) - {"Err"}
                statement = statement_of(node)
                return judged(lang, node.child_by_field_name("consequence"), errs, helpers, statement, set(), False,
                              source_reaches(condition.child_by_field_name("value"), helpers))
    if lang == "rust" and kind == "expression_statement" and node.named_child_count and node.named_children[0].type == "call_expression":
        call = node.named_children[0]
        passed = [a for a in arguments(call) if a is not None]
        told = last_name_of(call) in helpers.tell and any(d.type in CALLS for a in passed for d in [a, *descendants(a)]) \
            or last_name_of(call) == "inspect_err"
        if told and answers_with_its_own(node):
            return CARRIED_ON
    if kind in CALLS:
        return answered_by_helper(node, helpers) or chained(lang, node, helpers) or assigned_outside(lang, node, helpers)
    if lang == "python" and kind == "with_statement":
        clause = node.named_children[0] if node.named_children else None
        items = [d for d in descendants(clause) if d.type in CALLS] if clause is not None else []
        # `unheard` is the runtime's, imported where its body is not in sight
        body = node.child_by_field_name("body")
        if not any(last_name_of(c) in helpers.swallow | {"unheard"} or last_name_of(c) == "suppress" and reaches_rust(body, helpers)
                   for c in items):
            return ""
        body = node.child_by_field_name("body")
        later = later_siblings(node)
        if returns_a_value(body) and any(substitutes(s) for s in later):
            return REPORTED
        if bound_by(body) & {n for s in later for n in names_of(s)}:
            return CARRIED_ON
    return ""


def chained(lang: str, call, helpers: "Helpers") -> str:
    """A handler given to a chain: `.catch(..)` of a promise, `.exceptionally(..)` of a future, `.unwrap_or(..)` of a `Result` that
    was told of."""
    function = call.child_by_field_name("function") or call
    name = last_name_of(call)
    given = [a for a in arguments(call) if a is not None]
    holder, thrown_away = call.parent, False
    inner = call
    while holder is not None and (holder.type in ("unary_expression", "parenthesized_expression")
                                  or holder.type == "ternary_expression" and holder.child_by_field_name("condition") != inner):
        operator = holder.child_by_field_name("operator")
        thrown_away = thrown_away or operator is not None and text_of(operator) == "void"  # what follows `void` is no one's value
        inner, holder = holder, holder.parent
    used = holder is not None and not thrown_away and holder.type not in BLOCKS | {"expression_statement", "module"}
    if lang == "rust":
        if name in ("unwrap_or", "unwrap_or_default") and function.type == "field_expression" \
                and result_of_rust(function.child_by_field_name("value"), helpers) and not PLACEHOLDER.search(text_of(call)) \
                and "inspect_err" not in text_of(function):
            return REPORTED
        if name == "inspect_err" and call.parent is not None and call.parent.type == "field_expression":
            method = text_of(call.parent.child_by_field_name("field"))
            outer = call.parent.parent
            if method == "ok":
                # an absent value is no value of the SDK's; one that is then filled in is
                while outer is not None and outer.parent is not None and outer.parent.type == "field_expression" and method not in FILLS:
                    method = text_of(outer.parent.child_by_field_name("field"))
                    outer = outer.parent.parent
            if method in FILLS and outer is not None and not PLACEHOLDER.search(text_of(outer)):
                return REPORTED
        if name in ("unwrap_or_else", "map_or_else", "or_else") and given and given[0].type == "closure_expression":
            errs, body = parameter_and_body(given[0])
            if errs - {"_"} and body is not None and not hands_on(body, errs, helpers):
                values = values_given(lang, body) if body.type == "block" else [body]
                if any(not of_the_failure(v, errs) for v in values) \
                        and (tells(body, errs) or source_reaches(function.child_by_field_name("value"), helpers)):
                    return REPORTED
        return ""
    if lang == "typescript" and name == "then" and len(given) > 1:
        handler = given[1]  # what runs when the promise failed, as `catch` does
    elif (lang == "typescript" and name == "catch" or lang == "java" and name in ("exceptionally", "exceptionallyCompose")) and given:
        handler = given[0]
    else:
        return ""
    if handler.type in ("arrow_function", "function_expression", "lambda_expression"):
        errs, body = parameter_and_body(handler)
        if body is None:
            return ""
        of_rust = reaches_rust(function.child_by_field_name("object"), helpers)
        if body.type in BLOCKS:
            if not (tells(body, errs) or of_rust) or hands_on(body, errs, helpers):
                return ""
            if answers_of_its_own(lang, body, errs):
                return REPORTED
            return CARRIED_ON if used else ""
        told = tells(body, errs) or of_rust and not reaches_rust(body, helpers)
        if not told or of_the_failure(body, errs) or hands_on(body, errs, helpers):
            return ""
        return REPORTED if used else ""
    named = re.split(r"\.|::", text_of(handler))[-1]
    return CARRIED_ON if used and named not in helpers.deliver | DELIVERS else ""


def as_statement(call):
    """The statement that is the call and nothing else, or None: not every grammar wraps one."""
    if call.parent is None:
        return None
    if call.parent.type == "expression_statement":
        return call.parent
    return call if call.parent.type in BLOCKS | {"module"} else None


def answered_by_helper(call, helpers: "Helpers") -> str:
    """A call of the library given to a helper that answers a value of its own when what it runs fails."""
    if last_name_of(call) not in helpers.answers:
        return ""
    for given in (a for a in arguments(call) if a is not None):
        if reaches_rust(given, helpers) or given.type in IDENTIFIERS and text_of(given) in helpers.rust:
            return REPORTED
    return ""


def assigned_outside(lang: str, call, helpers: "Helpers") -> str:
    """A helper that keeps a failure to itself runs a closure that writes a value outside, and the value is used after."""
    statement = as_statement(call)
    if last_name_of(call) not in helpers.swallow or statement is None:
        return ""
    for closure in (a for a in arguments(call) if a is not None and (a.type in LAMBDAS or a.type in CALLABLES)):
        body = closure.child_by_field_name("body")
        if body is None:
            continue
        written = {name for name, _ in writes(lang, body)}
        for d in [body, *descendants(body)]:
            if d.type in CALLS and last_name_of(d) in ADDS:
                whole = called(d)[0]
                if "." in whole:
                    written.add(re.split(r"\.|::", whole)[0])
        written -= declared_in(body)
        if written & {n for s in later_siblings(statement) for n in names_of(s)}:
            return CARRIED_ON
    return ""


# ---- the helpers of one language's sources, known by what they do ------------------------------------------------

DEFINITIONS = frozenset({"function_definition", "function_declaration", "method_declaration", "method_definition", "local_function_statement",
                         "function_item"})


class Helpers:
    """`swallow`: callables that run a function they are given (or a block, for a context manager) and keep its failure to
    themselves. `deliver`: callables that hand on a failure they are given. `tell` (Rust): callables that are given a `Result`
    and only tell of its failure. Any other callable that is given a failure only tells of it."""

    @property
    def fed(self) -> "set[str]":
        """Callables whose every result is given to the library."""
        return self.fed_in - self.fed_out

    def __init__(self, swallow: "frozenset[str]" = frozenset(), deliver: "frozenset[str]" = frozenset()) -> None:
        self.swallow, self.deliver, self.tell = set(swallow), set(deliver), set()
        self.rust: "set[str]" = set()  # callables that call into the library, by every definition of the name
        self.fed_in: "set[str]" = set()  # callables called where the result is given to such a call
        self.fed_out: "set[str]" = set()  # and called anywhere else
        self.answers: "set[str]" = set()  # callables that run what they are given and answer their own value when it fails
        self.sources: "set[int]" = set()  # the texts read, so that one of them is not read again for its own file
        self.void: "set[str]" = set()  # synchronous callables that answer nothing, so no future, whatever their names


def defined(node) -> "tuple[str, list[tuple[str, str]], object]":
    name = node.child_by_field_name("name")
    parameters = node.child_by_field_name("parameters")
    out = []
    for p in (parameters.named_children if parameters is not None else []):
        kind = p.child_by_field_name("type")
        named = p.child_by_field_name("name") or p.child_by_field_name("pattern") or p
        out.append((next((text_of(d) for d in [named, *descendants(named)] if d.type in IDENTIFIERS), ""), text_of(kind) if kind else ""))
    return text_of(name) if name is not None else "", [p for p in out if p[0] not in ("self", "cls", "this")], node.child_by_field_name("body")


def inside_a_library_call(node, helpers: "Helpers") -> bool:
    """Whether `node` stands inside the arguments of a call into the library."""
    while node.parent is not None:
        if node.type in ("arguments", "argument_list") and node.parent.type in CALLS \
                and (is_entry(node.parent) or last_name_of(node.parent) in helpers.rust):
            return True
        node = node.parent
    return False


def goes_only_to_rust(node, helpers: "Helpers") -> bool:
    """Whether what `node` answers is given to the library: it stands in the arguments of a library call, or makes a variable
    whose every use does."""
    if inside_a_library_call(node, helpers):
        return True
    holder = node.parent
    while holder is not None and holder.type not in ("variable_declarator", "short_var_declaration", "let_declaration", "assignment"):
        if holder.type in BLOCKS or holder.type in DEFINITIONS:
            return False
        holder = holder.parent
    if holder is None:
        return False
    target = holder.child_by_field_name("name") or holder.child_by_field_name("pattern") or holder.child_by_field_name("left")
    if target is None or target.type not in IDENTIFIERS:
        return False
    name, scope = text_of(target), holder.parent
    while scope.parent is not None and scope.type not in DEFINITIONS:
        scope = scope.parent
    uses = [d for d in descendants(scope) if d.type in IDENTIFIERS and d.start_byte >= holder.end_byte and text_of(d) == name]
    return bool(uses) and all(inside_a_library_call(d, helpers) for d in uses)


def given_to_rust(tree_root, names: "set[str]", helpers: "Helpers") -> None:
    """Sorts every call of one of `names`, and every reference that hands one on, into given to the library or not."""
    for d in descendants(tree_root):
        if d.type not in CALLS:
            continue
        used = [(d, last_name_of(d))] + [(a, re.split(r"\.|::", text_of(a))[-1]) for a in arguments(d)
                                         if a is not None and a.type not in CALLS and a.type not in CALLABLES]
        for node, name in used:
            if name in names:
                (helpers.fed_in if goes_only_to_rust(node, helpers) else helpers.fed_out).add(name)


def helpers_of(lang: str, texts: "list[str]", root: Path = ROOT, values: "frozenset[str]" = frozenset(),
               known: "Helpers | None" = None) -> Helpers:
    """The helpers that the sources define, known by what their bodies do; a helper of a helper is found too. `known`: the
    helpers of the SDK around these sources."""
    found = Helpers()
    found.rust |= known.rust if known is not None else set()
    definitions, of_values, trees = [], set(), []  # `values`: the texts of the description's value classes
    for text in texts:
        found.sources.add(hash(text))
        source = parsed(lang, text, root)
        here = [n for n in descendants(source.tree.root_node) if n.type in DEFINITIONS]
        definitions += [defined(n) for n in here]
        of_values.update(range(len(definitions) - len(here), len(definitions)) if text in values else ())
        trees.append((text, source.tree))
        if lang == "python":
            found.void |= {defined(n)[0] for n in here if not text_of(n).startswith("async")
                           and not returns_a_value(n.child_by_field_name("body"))
                           and not any(d.type == "yield" for d in descendants(n, stop=CALLABLES))}
    calls: "dict[str, list[tuple[bool, set[str]]]]" = {}
    bodies = []
    elsewhere = {name for number, (name, _, body) in enumerate(definitions) if body is not None and number not in of_values}
    for number, (name, _, body) in enumerate(definitions):
        if body is not None:
            every = list(descendants(body))
            within = [(is_entry(d), last_name_of(d), d) for d in every if d.type in CALLS]
            bodies.append((every, within))
            if name and not (number in of_values and name in elsewhere):
                calls.setdefault(name, []).append((any(entry for entry, _, _ in within), {last for _, last, _ in within}))
    while True:
        more = {name for name, each in calls.items() if name not in found.rust and all(own or names & found.rust for own, names in each)}
        if not more:
            break
        found.rust |= more
    # who is given to the library: only a callable that has a handler can tell it a fact
    telling = {name for name, _, body in definitions if body is not None and name
               and any(d.type in HANDLERS for d in descendants(body))}
    for text, tree in trees:
        if any(name in text for name in telling):
            given_to_rust(tree.root_node, telling, found)
    for _ in range(3):
        for name, parameters, body in definitions:
            if not name or body is None:
                continue
            every = [body, *descendants(body)]
            for parameter, kind in parameters:
                if not parameter:
                    continue
                failing = re.search(r"(?i)error|exception|throwable", kind) or re.search(r"(?i)^(?:error|err|failed|failure|cause|raised|e)$", parameter)
                if failing and delivers(lang, body, parameter, found):
                    found.deliver.add(name)
                elif lang == "rust" and re.search(r"\bResult\b", kind) and any(
                        d.type == "let_condition" and text_of(d).startswith("let Err") and parameter in names_of(d) for d in every):
                    found.tell.add(name)
                runs = [d for d in every if d.type in CALLS and (
                    called(d)[0] == parameter or re.fullmatch(re.escape(parameter) + r"\??\.(?:run|get|accept|apply|call|invoke|Invoke)", called(d)[0])
                    or last_name_of(d) in found.swallow and parameter in names_of(d.child_by_field_name("arguments")))]
                if any(kept(lang, run, body, found) or last_name_of(run) in found.swallow for run in runs):
                    found.swallow.add(name)
                # any member of the parameter may be what runs it (`call.make()`)
                invoked = runs + [d for d in every if d.type in CALLS and called(d)[0].startswith(parameter + ".")]
                if invoked and (any(last_name_of(run) in found.answers for run in invoked)
                                or answers_for_what_it_runs(lang, body, invoked, found)):
                    found.answers.add(name)
            # a context manager: what its `yield` raises stays here
            if lang == "python" and any(d.type == "yield" and kept(lang, d, body, found) for d in every):
                found.swallow.add(name)
    return found


def answers_for_what_it_runs(lang: str, body, runs: list, found: "Helpers") -> bool:
    """Whether a failure of one of `runs` is answered in `body` with a value of the body's own."""
    def holds(node) -> bool:
        return node is not None and any(node.start_byte <= r.start_byte and r.end_byte <= node.end_byte for r in runs)

    for d in [body, *descendants(body)]:
        if d.type == "try_statement" and holds(d.child_by_field_name("body")):
            for clause in (c for c in d.children if c.type in HANDLERS):
                errs = caught_names(lang, clause)
                if not hands_on(clause, errs, found) and any(not of_the_failure(v, errs) for v in values_given(lang, clause)):
                    return True
        if lang == "rust" and d.type == "match_expression" and holds(d.child_by_field_name("value")):
            for arm in (a for a in descendants(d, stop=CALLABLES) if a.type == "match_arm"):
                pattern, value = arm.child_by_field_name("pattern"), arm.child_by_field_name("value")
                if pattern is None or value is None or not re.match(r"(?:Err\b|_$)", text_of(pattern)):
                    continue
                errs = names_of(pattern) - {"Err", "_"}
                if not hands_on(value, errs, found) and not of_the_failure(value, errs) and not raised(value):
                    return True
        if lang == "rust" and d.type == "call_expression" and last_name_of(d) in ("unwrap_or", "unwrap_or_default", "unwrap_or_else") \
                and holds(d.child_by_field_name("function")):
            return True
    return False


def delivers(lang: str, body, parameter: str, found: Helpers) -> bool:
    """Whether the body itself hands `parameter` to whoever waits: throws, stores or sends it. Answering it back is not that: the
    caller's own use of the answer is judged where the call stands."""
    every = [body, *descendants(body)]
    if any(d.type in CALLS and PRINTS.search(called(d)[0]) and d.child_by_field_name("arguments") is not None
           and parameter in names_of(d.child_by_field_name("arguments")) for d in every):
        return False  # it writes a warning with the failure: it tells of it
    for d in every:
        if d.type in ("throw_statement", "throw_expression", "raise_statement", "send_statement") and parameter in names_of(d):
            return True
        if d.type in ASSIGNMENTS and stores(lang, d, {parameter}, declared_in(body) | (
                # Python declares a local by assigning it
                {text_of(d.child_by_field_name("left"))} if lang == "python" and d.child_by_field_name("left") is not None
                and d.child_by_field_name("left").type == "identifier" else set())):
            return True
        if d.type in CALLS:
            given = d.child_by_field_name("arguments")
            if given is not None and parameter in names_of(given) and (last_name_of(d) in found.deliver or last_name_of(d) in DELIVERS
                                                                       or names_of(given) & DELIVERS):
                return True
    return False


def kept(lang: str, run, body, found: Helpers) -> bool:
    """Whether a failure of `run`, a node of `body`, goes no further: a handler around it does not hand it on."""
    if lang == "go":
        for d in descendants(body):
            if d.type == "defer_statement" and "recover()" in text_of(d):
                inside = next((c for c in descendants(d) if c.type == "if_statement" and "recover()" in text_of(c)), None)
                if inside is None or not hands_on(inside.child_by_field_name("consequence"), names_of(inside.child_by_field_name("initializer")
                                                  or inside.child_by_field_name("condition")) - {"recover"}, found):
                    return True
    node = run
    while node is not None and node.start_byte >= body.start_byte and node.end_byte <= body.end_byte:
        if node.type == "try_statement":
            tried = node.child_by_field_name("body")
            clauses = [c for c in node.children if c.type in HANDLERS]
            if tried is not None and tried.start_byte <= run.start_byte < tried.end_byte and any(
                    not hands_on(c, caught_names(lang, c), found) for c in clauses):
                return True
        if lang == "python" and node.type == "with_statement" and node.named_children and any(
                d.type in CALLS and last_name_of(d) in found.swallow | {"suppress"} for d in descendants(node.named_children[0])):
            return True
        if lang == "go" and node.type == "if_statement":
            first = node.child_by_field_name("initializer")
            branch = node.child_by_field_name("consequence")
            if first is not None and first.start_byte <= run.start_byte < first.end_byte and "!= nil" in text_of(node.child_by_field_name("condition")) \
                    and not hands_on(branch, bound_by(first), found) and not leaves(branch):
                return True
        if lang == "rust" and node.type == "if_expression":
            condition = node.child_by_field_name("condition")
            if condition is not None and text_of(condition).startswith("let Err") and condition.start_byte <= run.start_byte < condition.end_byte \
                    and not hands_on(node.child_by_field_name("consequence"), names_of(condition.child_by_field_name("pattern")) - {"Err"}, found):
                return True
        if lang == "rust" and node.type == "call_expression" and last_name_of(node) == "catch_unwind" and not raised(body):
            return True
        node = node.parent
    return False


def scan(lang: str, text: str, root: Path = ROOT, errors: "frozenset[str] | None" = None,
         helpers: "Helpers | None" = None) -> list[tuple[str, int, str]]:
    """(rule, line, what) for every decision the syntax tree of `text` shows."""
    source = parsed(lang, text, root)
    if helpers is not None and hash(text) in helpers.sources:
        own = helpers
    else:
        own = helpers_of(lang, [text], root, known=helpers)
    if helpers is not None and own is not helpers:
        own.swallow |= helpers.swallow
        own.deliver |= helpers.deliver
        own.tell |= helpers.tell
        own.void |= helpers.void
        own.rust |= helpers.rust
        own.fed_in |= helpers.fed_in
        own.fed_out |= helpers.fed_out
        own.answers |= helpers.answers
    helpers = own
    out: list[tuple[str, int, str]] = []

    def add(rule: str, node, what: str) -> None:
        out.append((rule, source.line(node), f"{what}: {source.code(node)}"[:160]))

    view = Rejections(source)
    errors = error_types(lang, [text]) | (errors or frozenset())
    variables = file_variables(source)
    stack = [source.tree.root_node]
    while stack:
        node = stack.pop()
        kind = node.type
        stack.extend(node.children)
        for found in rejections(view, node):
            add("VALIDATE", found, "a value of the caller's is rejected")
        if kind in ("comment", "line_comment", "block_comment"):
            continue
        if thrown := unobserved(lang, node, helpers.void):
            add("DROPPED", node, thrown)
        if answered_in_place(lang, node):
            add("DROPPED", node, IN_PLACE)
        if substituted := answered_for(lang, node, helpers):
            add("DROPPED", node, substituted)
        if built_type(lang, node) in errors and not (relays_the_envelope(node) or forwards_a_factory(node) or reports_a_host_fact(node, root)
                                                 or renders_the_catalogue(lang, node, root) or lang == "go" and carries_what_was_raised(node)):
            add("ERR-TEXT", node, "an error value the SDK builds itself")
        # ---- DEFAULT: a parameter default of a member
        if kind in ("default_parameter", "typed_default_parameter", "required_parameter", "optional_parameter", "parameter",
                    "object_assignment_pattern", "assignment_pattern"):
            value = Source.initialiser(node)
            name_node = node.child_by_field_name("name") or node.child_by_field_name("pattern") or node.child_by_field_name("left")
            if name_node is None:
                name_node = next((c for c in reversed(node.named_children) if c.type == "identifier" and not same(c, value)), None)
            name = text_of(name_node) if name_node is not None else ""
            if value is not None and source.is_member(name) and source.decided(value):
                add("DEFAULT", node, f"a parameter default of member `{name}`")
            continue
        # ---- DEFAULT: a field or property initialiser of a member
        if kind in ("public_field_definition", "property_declaration", "field_definition"):
            name_node = node.child_by_field_name("name") or next((c for c in node.named_children if c.type in ("identifier", "property_identifier")), None)
            value = Source.initialiser(node)
            head = text_of(node).split("=", 1)[0]
            constant = re.search(r"\bstatic\b", head) and re.search(r"\breadonly\b|\bconst\b", head)
            if name_node is not None and value is not None and not constant and source.is_member(text_of(name_node)) and source.decided(value):
                add("DEFAULT", node, f"an initialiser of member `{text_of(name_node)}`")
        elif kind == "variable_declarator" and node.parent is not None and (
                node.parent.type == "field_declaration" or (node.parent.parent is not None and node.parent.parent.type == "field_declaration")):
            declaration = node.parent if node.parent.type == "field_declaration" else node.parent.parent
            head = text_of(declaration).split("=", 1)[0]
            constant = re.search(r"\bconst\b", head) or (re.search(r"\bstatic\b", head) and re.search(r"\b(?:final|readonly)\b", head))
            name_node = node.child_by_field_name("name") or (node.named_children[0] if node.named_children else None)
            value = Source.initialiser(node)
            if name_node is not None and value is not None and not constant and source.is_member(text_of(name_node)) and source.decided(value):
                add("DEFAULT", node, f"an initialiser of member `{text_of(name_node)}`")
        elif kind == "assignment" and lang == "python":
            holder = Source.enclosing(node, CALLABLES | CLASSES)
            left, right = node.child_by_field_name("left"), node.child_by_field_name("right")
            annotation = node.child_by_field_name("type")
            class_constant = annotation is not None and re.match(r"(?:typing\.)?(?:ClassVar|Final)\b", text_of(annotation))
            if holder is not None and holder.type == "class_definition" and left is not None and right is not None and left.type == "identifier" and not class_constant:
                value = unwrap(right)
                if value is not None and value.type == "call" and callee(lang, value)[0] == "field":
                    keyword = next((c for c in descendants(value) if c.type == "keyword_argument" and text_of(c.child_by_field_name("name")) == "default"), None)
                    value = keyword.child_by_field_name("value") if keyword is not None else None
                if value is not None and source.is_member(text_of(left)) and source.decided(value):
                    add("DEFAULT", node, f"an initialiser of member `{text_of(left)}`")
        # ---- DEFAULT: a member named in a literal with a decided value (a Rust or Go struct literal, a C# object initialiser)
        if kind in ("field_initializer", "keyed_element") or (kind == "assignment_expression" and node.parent is not None and node.parent.type == "initializer_expression"):
            named = node.named_children
            if len(named) >= 2 and source.is_member(last_name(named[0])) and source.decided(named[-1]):
                holder = Source.enclosing(node, CALLABLES)
                name = text_of(holder.child_by_field_name("name")) if holder is not None and holder.child_by_field_name("name") is not None else ""
                if canon(name) in ("default", "new") or lang == "rust" and Source.enclosing(node, frozenset({"impl_item"})) is not None and "Default for" in text_of(Source.enclosing(node, frozenset({"impl_item"}))).split("{", 1)[0]:
                    add("DEFAULT", node, f"a constructor value of member `{last_name(named[0])}`")
        # ---- DEFAULT: a fallback
        if kind in ("binary_expression", "boolean_operator", "binary_operator"):
            operator = operator_of(node)
            right = node.child_by_field_name("right") or (node.named_children[-1] if node.named_children else None)
            left = node.child_by_field_name("left") or (node.named_children[0] if node.named_children else None)
            for_member = left is not None and bool(source.read_member(left))
            if operator == "??" and right is not None and (source.decided(right) or for_member and source.computed(right)):
                add("DEFAULT", node, "a fallback value")
            elif operator in ("||", "or") and lang in ("typescript", "python") and right is not None and (
                    source.decided(right, truth=False) or for_member and source.computed(right)):
                add("DEFAULT", node, "a fallback value")
            elif lang == "go" and operator == "*":
                left = node.child_by_field_name("left") or node.named_children[0]
                pair = (unwrap(left), unwrap(right))
                if any(GO_TIME_UNIT.match(text_of(p)) for p in pair if p is not None) and any(nonzero_number(p) or source.named_constant(p) for p in pair):
                    add("POLICY", node, "a length of time the SDK chooses")
        elif kind in ASSIGNMENTS and operator_of(node) in ("??=", "||="):
            left, right = sides(node)
            if right is not None and (source.decided(right, truth=operator_of(node) == "??=")
                                      or left is not None and source.member_of(squeeze(text_of(left))) and source.computed(right)
                                      and not source.fills_its_own_property(node, left)):
                add("DEFAULT", node, "a fallback value")
        elif kind in CONDITIONALS:
            named = node.named_children
            condition = node.child_by_field_name("condition") or (named[1] if lang == "python" and len(named) == 3 else named[0] if named else None)
            arms = [unwrap(c) for c in named if not same(c, condition)]
            tested = squeeze(text_of(condition)) if condition is not None else ""
            # one arm hands the tested value on (`x`, `x!`, `x.Value`, `*x`); the other is what the SDK puts in its place
            carried = [arm for arm in arms if arm is not None and re.search(
                r"(?<![\w.])" + re.escape(re.sub(r"^[*&]|!$|\.(?:Value|unwrap\(\)|get\(\))$", "", squeeze(text_of(arm)))) + r"(?![\w(\[])", tested)]
            if condition is not None and NULL_TEST.search(text_of(condition)) and carried and any(
                    source.decided(arm, truth=False) for arm in arms if arm is not None and not any(same(arm, c) for c in carried)):
                add("DEFAULT", node, "a value chosen when a member is absent")
        elif kind == "match_arm":
            pattern = node.child_by_field_name("pattern")
            value = node.child_by_field_name("value")
            if pattern is not None and value is not None and text_of(pattern).strip() == "None" and source.decided(value, truth=False):
                add("DEFAULT", node, "a value chosen when a member is absent")
        # ---- DEFAULT: an assignment under a test that the member is unset
        if kind in IFS:
            condition = node.child_by_field_name("condition") or (node.named_children[0] if node.named_children else None)
            body = node.child_by_field_name("consequence") or node.child_by_field_name("body") or (node.named_children[1] if len(node.named_children) > 1 else None)
            tested = squeeze(text_of(condition)) if condition is not None else ""
            if body is not None and tested:
                for inner in descendants(body, stop=CALLABLES | IFS):
                    if inner.type in ASSIGNMENTS and operator_of(inner) in ("=", ""):
                        left, right = sides(inner)
                        target = squeeze(text_of(left)) if left is not None else ""
                        if target and right is not None and (source.decided(right) or source.member_of(target) and not source.static_slot(target) and source.computed(right)) and re.search(r"(?<![\w.])" + re.escape(target) + r"(?![\w(\[])", tested) and (
                                any(re.search(re.escape(target) + r"\)? ?" + p, tested) for p in UNSET_TEST[:2])
                                or re.search(r"(?:!|\bnot )\(?" + re.escape(target), tested) or any(re.search(p + r"\(?" + re.escape(target), tested) for p in UNSET_TEST[2:])):
                            add("DEFAULT", inner, f"a value assigned when `{text_of(left)}` is unset")
        # ---- DEFAULT: what a branch chooses when a member is unset
        for branch, what_node in unset_branch_nodes(source, node):
            for found, what in source.chosen(what_node):
                add("DEFAULT", found, what)
        # ---- DEFAULT: a decided member beside a spread (the caller's members and one of the SDK's own)
        if kind in ("dictionary", "object", "field_initializer_list") and any(c.type in ("dictionary_splat", "spread_element", "base_field_initializer") for c in node.named_children):
            for entry in node.named_children:
                if entry.type in ("pair", "field_initializer") and len(entry.named_children) >= 2:
                    key = text_of(entry.named_children[0]).strip("\"'")
                    if source.is_member(key) and source.decided(entry.named_children[-1]):
                        add("DEFAULT", entry, f"a value of member `{key}` beside a spread")
        # ---- DEFAULT: a member of a literal whose address is taken (Go)
        if lang == "go" and kind == "unary_expression" and text_of(node).startswith("&") and node.named_children and node.named_children[-1].type == "composite_literal":
            body = node.named_children[-1].child_by_field_name("body")
            for entry in (body.named_children if body is not None else []):
                if entry.type == "keyed_element" and len(entry.named_children) >= 2:
                    key = last_name(entry.named_children[0])
                    value = entry.named_children[-1]
                    if source.is_member(key) and source.decided(value) and text_of(unwrap(value)).strip('"`') not in catalogue_words(root):
                        add("DEFAULT", entry, f"a value of member `{key}`")
        # ---- DEFAULT: what a missing key is replaced by
        if kind == "except_clause" and re.match(r"except\s*\(?[\w\s,.]*\bKeyError\b", text_of(node)):
            for inner in descendants(node, stop=CALLABLES):
                if inner.type == "assignment" and inner.child_by_field_name("right") is not None and source.decided(inner.child_by_field_name("right"), truth=False):
                    add("DEFAULT", inner, "a value chosen when a key is missing")
                if inner.type in RETURNS and inner.named_children and source.decided(inner.named_children[0], truth=False):
                    add("DEFAULT", inner, "a value chosen when a key is missing")
        # ---- POLICY: a bounded retry
        if lang == "python" and kind == "for_statement":
            over, body = node.child_by_field_name("right"), node.child_by_field_name("body")
            if over is not None and over.type == "call" and callee(lang, over)[0] == "range" and body is not None and any(
                    nonzero_number(a) or source.named_constant(a) for a in arguments(over)) and any(d.type == "try_statement" for d in descendants(body, stop=CALLABLES)):
                add("POLICY", node, "a number of attempts the SDK chooses")
        # ---- calls
        if kind in CALLS:
            name, whole = callee(lang, node)
            given = arguments(node)
            if FALLBACK_CALL.match(name) and (name != "Or" or whole == "cmp.Or"):
                values = [closure_value(a) for a in given]
                first_only = name in ("map_or", "map_or_else")
                candidates = values[:1] if first_only else values[2:] if name == "getattr" else values[1:] if name in ("getOrDefault", "setdefault", "requireNonNullElse", "requireNonNullElseGet") else values
                receiver = squeeze(whole[: -len(name)].rstrip(".?: ")) if whole.endswith(name) else ""
                if lang == "java":
                    receiver = squeeze(whole.rsplit(".", 1)[0]) if "." in whole else ""
                for_member = bool(receiver) and bool(source.member_of(receiver))
                if any(v is not None and (source.decided(v, truth=not first_only) or for_member and source.computed(v)) for v in candidates):
                    add("DEFAULT", node, "a fallback value")
            if lang == "rust" and name == "or" and any(a is not None and source.decided(a, truth=False) for a in given):
                add("DEFAULT", node, "a fallback value")
            if CLAMP_CALL.match(name) and any(nonzero_number(a) or source.named_constant(a) for a in given):
                add("POLICY", node, "a limit the SDK chooses")
            if (WAIT_CALL.match(name) or DURATION_CALL.match(name)) and any(
                    (nonzero_number(d) and not unit_factor(d)) or (d.type in NAMES and d.parent is not None and d.parent.type not in NAMES and source.named_constant(d)
                                          and not TIME_UNIT.match(last_name(d)))  # a unit is not a length
                    for a in given if a is not None for d in descendants(a, stop=CALLABLES)):
                add("POLICY", node, "a length of time the SDK chooses")
            if CASE_CALL.match(name) or (REPLACE_CALL.match(name) and sum(1 for a in given if a is not None and a.type in STRINGS) >= 2):
                add("REWRITE", node, "a name or text the SDK respells")
        # ---- CACHE: a callable that looks a key up in a field of its object and, when it misses, stores under a key in the same field
        if kind in CALLABLES and kind not in ANONYMOUS:
            for owner, store in cache_stores(lang, node) + memo_stores(source, node, variables):
                add("CACHE", store, f"a result kept in `{owner}` and reused")
    return sorted(set(out), key=lambda f: (f[1], f[0], f[2]))


def main(argv: list[str]) -> int:
    for arg in argv:
        lang, path = arg.split(":", 1)
        for rule, line, what in scan(lang, Path(path).read_text(encoding="utf-8", errors="replace")):
            print(f"{rule} {path}:{line}: {what}")
    return 0


if __name__ == "__main__":
    import sys

    raise SystemExit(main(sys.argv[1:]))
