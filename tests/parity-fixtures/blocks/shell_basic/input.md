# Shell

```shell alias=pods cwd=~/infra timeout=60000 output=json
kubectl get pods -n {{NAMESPACE}} -o json
```

```shell cwd=.
echo one
echo "two {{TOKEN}}"
```
