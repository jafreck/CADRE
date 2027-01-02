import math


def portable(value: object, *, max_depth: int = 48) -> object:
    """Return a JSON tree, copying repeated containers independently as on the wire."""
    stack: set[int] = set()

    def visit(item: object) -> object:
        if item is None or type(item) is bool:
            return item
        if type(item) is str:
            item.encode()
            return item
        if type(item) in (int, float) and isinstance(item, (float, int)):
            if abs(item) <= 2**53 - 1 and (item != 0 or math.copysign(1, item) > 0):
                return item
            raise ValueError("Non-portable JSON number")
        if id(item) in stack or len(stack) >= max_depth:
            raise ValueError("Expected acyclic portable JSON")
        stack.add(id(item))
        result: object
        if type(item) is dict:
            result = {}
            for key, child in item.items():
                if type(key) is not str:
                    raise TypeError("Expected a JSON string key")
                key.encode()
                result[key] = visit(child)
        elif type(item) is list:
            result = [visit(child) for child in item]
        else:
            raise TypeError("Expected portable JSON")
        stack.remove(id(item))
        return result

    return visit(value)
