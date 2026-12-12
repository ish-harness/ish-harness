class Target:
    def read(self):
        return "not delegated"


class Other:
    def read(self):
        return client.invoke("agent.run")


class DirectTarget:
    def run(self):
        return _ish_core.ish_invoke_json_py(Op.AgentRun, "{}")
