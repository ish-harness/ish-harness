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
  CACHE    a result kept in an instance field and reused: one callable that looks a key up in a field of its object and stores under
           a key in the same field.

A member is recognised by its name in any casing (`max_turns`, `maxTurns`, `MaxTurns`), never by the function or file it is in.
Needs the tree-sitter grammars of sdks/python's `dev` extra, like sdks/conformance/check_wrapper_only.py.
"""

from __future__ import annotations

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
                if value is not None and self.decided(value, truth=False):
                    out.append((node, "a value returned where a member is unset"))
            elif node.type in ASSIGNMENTS and operator_of(node) in ("=", ""):
                left, right = sides(node)
                if left is not None and right is not None and self.member_of(squeeze(text_of(left))) and self.decided(right):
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
        stack.extend(c for c in current.children if c.type not in stop)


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


def scan(lang: str, text: str, root: Path = ROOT) -> list[tuple[str, int, str]]:
    """(rule, line, what) for every decision the syntax tree of `text` shows."""
    source = Source(lang, text, root)
    out: list[tuple[str, int, str]] = []

    def add(rule: str, node, what: str) -> None:
        out.append((rule, source.line(node), f"{what}: {source.code(node)}"[:160]))

    stack = [source.tree.root_node]
    while stack:
        node = stack.pop()
        kind = node.type
        stack.extend(node.children)
        if kind in ("comment", "line_comment", "block_comment"):
            continue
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
            if operator == "??" and right is not None and source.decided(right):
                add("DEFAULT", node, "a fallback value")
            elif operator in ("||", "or") and lang in ("typescript", "python") and right is not None and source.decided(right, truth=False):
                add("DEFAULT", node, "a fallback value")
            elif lang == "go" and operator == "*":
                left = node.child_by_field_name("left") or node.named_children[0]
                pair = (unwrap(left), unwrap(right))
                if any(GO_TIME_UNIT.match(text_of(p)) for p in pair if p is not None) and any(nonzero_number(p) or source.named_constant(p) for p in pair):
                    add("POLICY", node, "a length of time the SDK chooses")
        elif kind in ASSIGNMENTS and operator_of(node) in ("??=", "||="):
            _, right = sides(node)
            if right is not None and source.decided(right, truth=operator_of(node) == "??="):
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
                        if target and right is not None and source.decided(right) and re.search(r"(?<![\w.])" + re.escape(target) + r"(?![\w(\[])", tested) and (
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
                if any(v is not None and source.decided(v, truth=not first_only) for v in candidates):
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
            for owner, store in cache_stores(lang, node):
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
