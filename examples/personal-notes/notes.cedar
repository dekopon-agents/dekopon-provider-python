@id("notes-session")
permit(principal in Dekopon::Group::"readers",
       action == Dekopon::Action::"agent.prompt",
       resource == Dekopon::Agent::"notebook")
when { context.via == "console" };

@id("notes-sql")
permit(principal in Dekopon::Group::"readers",
       action in [Dekopon::Action::"python.sqlite-eval", Dekopon::Action::"turso.exec"],
       resource)
when { context.via == "console" && context.agent == "notebook" };
