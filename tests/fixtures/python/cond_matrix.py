import enum


class Color(enum.Enum):
    RED = 1


class User:
    def __init__(self, name, tags):
        self.name = name
        self.tags = tags
        self.manager = None

    def is_admin(self):
        return "admin" in self.tags

    @property
    def upper(self):
        return self.name.upper()


def visit(i, name, items, user, maybe, price, color):
    seen = i  # HERE
    return seen


for i in range(6):
    visit(
        i,
        "ann" if i == 3 else "bob",
        list(range(i)),
        User("u%d" % i, ["admin"] if i == 3 else []),
        "set" if i == 3 else None,
        i * 1.5,
        Color.RED,
    )
