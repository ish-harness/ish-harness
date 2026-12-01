class Target {
  run(): string {
    return "local implementation";
  }
}

class Other {
  run(): string {
    return client.invoke("agent.run");
  }
}
