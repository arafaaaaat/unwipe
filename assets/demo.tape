Output assets/demo.gif

Set Shell "bash"
Set FontSize 15
Set Width 960
Set Height 540
Set Padding 20
Set Theme "Catppuccin Mocha"
Set TypingSpeed 35ms

Hide
Set TypingSpeed 1ms
Type `export PATH="$PWD/target/release:$PATH" PS1="$ "`
Enter
Type `TMP_DEMO=$(mktemp -d) && cd "$TMP_DEMO"`
Enter
Type `mkdir -p src && git init -qb main`
Enter
Type `printf ".env\n*.db*\n" > .gitignore && printf "export const auth = true;\n" > src/auth.ts && printf "DATABASE_URL=sqlite:./app.db\n" > .env`
Enter
Type `sqlite3 app.db "PRAGMA journal_mode=WAL; CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT); WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 10000) INSERT INTO users SELECT x, 'user_' || x || '@example.com' FROM c;" >/dev/null`
Enter
Type `git add .gitignore src/auth.ts && git -c user.name=Demo -c user.email=demo@example.com commit -qm "seed" && unwipe init >/dev/null`
Enter
Sleep 1.2s
Type `clear`
Enter
Sleep 300ms
Set TypingSpeed 35ms
Show

Type `unwipe snap "before auth refactor"`
Enter
Sleep 900ms

Type `rm .env && sqlite3 app.db "DROP TABLE users;"`
Enter
Sleep 600ms

Type `unwipe diff`
Enter
Sleep 1.3s

Type `unwipe undo`
Enter
Sleep 1.1s

Type `ls -la .env && sqlite3 app.db "SELECT COUNT(*) FROM users;"`
Enter
Sleep 2s

Hide
Type@1ms `cd /tmp && rm -rf "$TMP_DEMO"`
Enter
Sleep 200ms
